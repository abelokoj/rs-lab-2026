//! Selects text between two points.

use std::ops::Range;

use rupdf_core::{Point, Quad, Rect};

use crate::flat::Joint;
use crate::frame::{Extent, Frame, touches};
use crate::{Line, TextPage};

/// Gap in em up to which neighboring parts of a line share one quad.
const QUAD_GAP: f32 = 0.5;

/// What a selection grows to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SelectionMode {
    /// Single characters.
    #[default]
    Character,
    /// Whole words.
    Word,
    /// Whole lines.
    Line,
    /// Whole blocks.
    Block,
}

/// Selected text.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Selection {
    /// The characters, as indexes into [`TextPage::chars`].
    pub chars: Range<u32>,
    /// The middle of the edge at which the selection starts.
    pub start: Point,
    /// The middle of the edge at which it ends.
    pub end: Point,
}

/// Where a point falls in the text.
#[derive(Debug, Clone, Copy)]
struct Hit {
    /// Closest line and character.
    line: usize,
    char: u32,
    /// Index of the character that a caret at this point stands before.
    caret: u32,
}

impl TextPage {
    /// Selects the text between two points, in either order.
    ///
    /// Each point counts for the closest text. In [`SelectionMode::Character`] two points at one
    /// place select nothing; the other modes select the word, line, or block there. The start and
    /// end of the result are the points moved to the edges of the selected text.
    #[must_use]
    pub fn select(&self, a: Point, b: Point, mode: SelectionMode) -> Selection {
        let (Some(a), Some(b)) = (self.hit(a), self.hit(b)) else {
            return Selection::default();
        };
        let (first, last) = if (a.char, a.caret) <= (b.char, b.caret) {
            (a, b)
        } else {
            (b, a)
        };
        let chars = match mode {
            SelectionMode::Character => first.caret.min(last.caret)..first.caret.max(last.caret),
            SelectionMode::Word => self.word_at(&first).start..self.word_at(&last).end,
            SelectionMode::Line => self.grow(first.line, last.line, |line| line.is_joined),
            SelectionMode::Block => self.grow(first.line, last.line, |line| !line.starts_block),
        };
        let edge = |index: u32, is_end: bool| {
            let line = self.line_of(index).and_then(|line| self.lines.get(line))?;
            let ch = self.chars.get(index as usize)?;
            Some(edge_of(line, ch.quad, is_end != (ch.bidi_level % 2 == 1)))
        };
        let (start, end) = if chars.is_empty() {
            // Nothing is selected, but the caret still has a place.
            let place = edge(first.caret, false)
                .or_else(|| edge(first.caret.checked_sub(1)?, true))
                .unwrap_or_default();
            (place, place)
        } else {
            (
                edge(chars.start, false).unwrap_or_default(),
                edge(chars.end - 1, true).unwrap_or_default(),
            )
        };
        Selection { chars, start, end }
    }

    /// Returns the areas to highlight between two points, one for each line.
    #[must_use]
    pub fn highlight(&self, a: Point, b: Point) -> Vec<Quad> {
        self.quads(self.select(a, b, SelectionMode::Character).chars)
    }

    /// Returns the areas of a range of characters.
    ///
    /// Each line gives one quad, or more if the range covers separate parts of a line that mixes
    /// writing directions.
    #[must_use]
    pub fn quads(&self, chars: Range<u32>) -> Vec<Quad> {
        let mut quads = Vec::new();
        for (line, part) in self.parts(chars) {
            let frame = line.frame();
            let mut extents: Vec<Extent> = self
                .chars
                .get(part.start as usize..part.end as usize)
                .unwrap_or_default()
                .chunk_by(|a, b| a.bidi_level == b.bidi_level)
                .map(|run| extent_of(frame, run.iter().map(|ch| ch.quad)))
                .collect();
            extents.sort_by(|a, b| a.u0.total_cmp(&b.u0));
            let mut joined: Vec<Extent> = Vec::with_capacity(extents.len());
            for extent in extents {
                match joined.last_mut() {
                    Some(last) if extent.u0 - last.u1 <= QUAD_GAP * line.size => {
                        *last = last.enclose(extent);
                    }
                    _ => joined.push(extent),
                }
            }
            quads.extend(
                joined
                    .into_iter()
                    .map(|extent| frame.quad(extent, line.is_vertical())),
            );
        }
        quads
    }

    /// Returns the text of a range of characters, with a line break after each line.
    ///
    /// Words marked as broken between two lines are joined.
    #[must_use]
    pub fn copy(&self, chars: Range<u32>) -> String {
        let parts: Vec<(&Line, Range<u32>)> = self.parts(chars).collect();
        let mut text = String::new();
        for (index, (line, part)) in parts.iter().enumerate() {
            let letters = self
                .chars
                .get(part.start as usize..part.end as usize)
                .unwrap_or_default();
            text.extend(letters.iter().map(|ch| ch.c));
            if let Some((next, _)) = parts.get(index + 1) {
                if self.joint(line, next) == Joint::Hyphen {
                    text.pop();
                } else if !next.is_joined {
                    text.push('\n');
                }
            }
        }
        text
    }

    /// Returns the text inside an area, with a line break after each line.
    ///
    /// A character belongs to the area when its center does.
    #[must_use]
    pub fn copy_area(&self, area: Rect) -> String {
        let mut text = String::new();
        for line in &self.lines {
            if !touches(line.bbox, area) {
                continue;
            }
            let inside: String = self
                .line_chars(line)
                .iter()
                .filter(|ch| {
                    let bounds = ch.quad.bounds();
                    area.contains(Point::new(
                        f32::midpoint(bounds.x0, bounds.x1),
                        f32::midpoint(bounds.y0, bounds.y1),
                    ))
                })
                .map(|ch| ch.c)
                .collect();
            if inside.trim().is_empty() {
                continue;
            }
            if !(text.is_empty() || line.is_joined) {
                text.push('\n');
            }
            text.push_str(&inside);
        }
        text
    }

    /// Returns the lines that a range of characters touches, each with its part of the range.
    pub(crate) fn parts(&self, chars: Range<u32>) -> impl Iterator<Item = (&Line, Range<u32>)> {
        let first = self
            .lines
            .partition_point(|line| line.chars.end <= chars.start);
        self.lines
            .iter()
            .skip(first)
            .take_while(move |line| line.chars.start < chars.end)
            .map(move |line| {
                let part = line.chars.start.max(chars.start)..line.chars.end.min(chars.end);
                (line, part)
            })
            .filter(|(_, part)| !part.is_empty())
    }

    /// Finds the text closest to a point.
    fn hit(&self, point: Point) -> Option<Hit> {
        let (index, line) = self
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| !line.chars.is_empty())
            .min_by(|a, b| {
                self.distance(a.1, point)
                    .total_cmp(&self.distance(b.1, point))
            })?;
        let frame = line.frame();
        let u = frame.u(point);
        let (offset, extent, ch) = (line.chars.start..)
            .zip(self.line_chars(line))
            .map(|(offset, ch)| (offset, frame.extent(ch.quad), ch))
            .min_by(|a, b| outside(u, a.1.u0, a.1.u1).total_cmp(&outside(u, b.1.u0, b.1.u1)))?;
        let is_right_half = u > f32::midpoint(extent.u0, extent.u1);
        let is_past = is_right_half != (ch.bidi_level % 2 == 1);
        Some(Hit {
            line: index,
            char: offset,
            caret: offset + u32::from(is_past),
        })
    }

    /// Returns the square of the distance between a point and a line.
    fn distance(&self, line: &Line, point: Point) -> f32 {
        let frame = line.frame();
        let (point, area) = if frame == Frame::HORIZONTAL {
            (point, line.bbox)
        } else {
            let extent = extent_of(frame, self.line_chars(line).iter().map(|ch| ch.quad));
            (
                Point::new(frame.u(point), frame.v(point)),
                Rect {
                    x0: extent.u0,
                    y0: extent.v0,
                    x1: extent.u1,
                    y1: extent.v1,
                },
            )
        };
        let (dx, dy) = (
            outside(point.x, area.x0, area.x1),
            outside(point.y, area.y0, area.y1),
        );
        dx * dx + dy * dy
    }

    /// Returns the word at a place, or the space there.
    fn word_at(&self, hit: &Hit) -> Range<u32> {
        self.lines
            .get(hit.line)
            .and_then(|line| self.words(line).find(|word| word.contains(&hit.char)))
            .unwrap_or(hit.char..hit.char + 1)
    }

    /// Returns the characters from one line to another, with the lines around them that belong to
    /// the same group. `continues` tells which lines belong to the group of the line before them.
    fn grow(&self, first: usize, last: usize, continues: impl Fn(&Line) -> bool) -> Range<u32> {
        let starts_here = |index: &usize| !self.lines.get(*index).is_some_and(&continues);
        let first = (0..=first).rev().find(starts_here).unwrap_or(0);
        let end = (last + 1..self.lines.len())
            .find(starts_here)
            .unwrap_or(self.lines.len());
        match (self.lines.get(first), self.lines.get(end - 1)) {
            (Some(first), Some(last)) => first.chars.start..last.chars.end,
            _ => 0..0,
        }
    }
}

/// Returns how far a value lies outside an interval.
fn outside(value: f32, low: f32, high: f32) -> f32 {
    (low - value).max(value - high).max(0.0)
}

fn extent_of(frame: Frame, quads: impl Iterator<Item = Quad>) -> Extent {
    quads.fold(Extent::INVALID, |all, quad| all.enclose(frame.extent(quad)))
}

/// Returns the middle of the left or right edge of a character, or the top or bottom one in
/// vertical text.
fn edge_of(line: &Line, quad: Quad, is_far: bool) -> Point {
    let frame = line.frame();
    let extent = frame.extent(quad);
    frame.point(
        if is_far { extent.u1 } else { extent.u0 },
        f32::midpoint(extent.v0, extent.v1),
    )
}
