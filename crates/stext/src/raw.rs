//! Content on its way from the drawing events to a [`TextPage`](crate::TextPage).

use std::sync::Arc;

use rupdf_core::{ColorRgba8, Matrix, Point, Rect};
use rupdf_display::Image;

use crate::frame::Frame;
use crate::{Style, TableKind, TextChar, TextRole, VectorBlock};

/// A character with what grouping needs to know about it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RawChar {
    pub(crate) ch: TextChar,
    /// Position on the baseline before and after the character, in page space.
    pub(crate) pen: Point,
    pub(crate) end: Point,
    pub(crate) frame: Frame,
    pub(crate) is_vertical: bool,
    /// Whether it starts a cluster: characters of one glyph and marks stay together.
    pub(crate) starts: bool,
    /// Structure element, or 0.
    pub(crate) node: u32,
    /// Position in painting order.
    pub(crate) seq: u32,
}

/// Characters on one baseline, in reading order.
#[derive(Debug, Clone)]
pub(crate) struct RawLine {
    pub(crate) chars: Vec<RawChar>,
    pub(crate) frame: Frame,
    pub(crate) is_vertical: bool,
    /// Extent along the baseline.
    pub(crate) u0: f32,
    pub(crate) u1: f32,
    /// Position of the baseline.
    pub(crate) v: f32,
    pub(crate) size: f32,
    pub(crate) bbox: Rect,
    pub(crate) is_rtl: bool,
    /// Structure element that forms the block of this line, or 0.
    pub(crate) node: u32,
    pub(crate) seq: u32,
}

impl RawLine {
    /// Returns `true` for lines that run from left to right or right to left across the page.
    pub(crate) fn is_level(&self) -> bool {
        !self.is_vertical && self.frame.is_parallel(Frame::HORIZONTAL, 0.005)
    }

    pub(crate) fn letters(&self) -> impl DoubleEndedIterator<Item = char> + Clone {
        self.chars.iter().map(|raw| raw.ch.c)
    }

    /// Returns `true` if every visible character is bold.
    pub(crate) fn is_bold(&self) -> bool {
        self.chars
            .iter()
            .all(|raw| raw.ch.c.is_whitespace() || raw.ch.style.contains(Style::BOLD))
    }

    /// Returns the width in em.
    pub(crate) fn width_in_em(&self) -> f32 {
        if self.size > 0.0 {
            (self.u1 - self.u0) / self.size
        } else {
            0.0
        }
    }
}

/// A piece of the page, before its characters are moved to the page's own storage.
#[derive(Debug, Clone)]
pub(crate) struct RawBlock {
    pub(crate) content: RawContent,
    pub(crate) bbox: Rect,
    /// Structure element, or 0.
    pub(crate) node: u32,
    pub(crate) seq: u32,
}

#[derive(Debug, Clone)]
pub(crate) enum RawContent {
    Text(RawText),
    Image(RawImage),
    Vector(VectorBlock),
    Table(RawTable),
}

#[derive(Debug, Clone)]
pub(crate) struct RawText {
    pub(crate) lines: Vec<RawLine>,
    pub(crate) role: TextRole,
}

#[derive(Debug, Clone)]
pub(crate) struct RawImage {
    pub(crate) image: Image,
    pub(crate) transform: Matrix,
    pub(crate) alternate: Option<Arc<str>>,
    pub(crate) stencil_color: Option<ColorRgba8>,
}

#[derive(Debug, Clone)]
pub(crate) struct RawTable {
    pub(crate) kind: TableKind,
    pub(crate) column_edges: Vec<f32>,
    pub(crate) row_edges: Vec<f32>,
    pub(crate) header_rows: usize,
    pub(crate) cells: Vec<RawCell>,
}

#[derive(Debug, Clone)]
pub(crate) struct RawCell {
    pub(crate) row: usize,
    pub(crate) column: usize,
    pub(crate) row_span: usize,
    pub(crate) column_span: usize,
    pub(crate) bbox: Rect,
    pub(crate) lines: Vec<RawLine>,
}

impl RawBlock {
    /// Makes a block of lines, which must not be empty.
    pub(crate) fn text(lines: Vec<RawLine>, role: TextRole) -> Self {
        Self {
            bbox: lines
                .iter()
                .fold(Rect::INVALID, |area, line| area.enclose(line.bbox)),
            node: lines.first().map_or(0, |line| line.node),
            seq: lines.iter().map(|line| line.seq).min().unwrap_or(0),
            content: RawContent::Text(RawText { lines, role }),
        }
    }

    pub(crate) fn as_text(&self) -> Option<&RawText> {
        match &self.content {
            RawContent::Text(text) => Some(text),
            _ => None,
        }
    }

    pub(crate) fn as_text_mut(&mut self) -> Option<&mut RawText> {
        match &mut self.content {
            RawContent::Text(text) => Some(text),
            _ => None,
        }
    }
}

impl RawText {
    /// Returns the font size of the longest line.
    pub(crate) fn size(&self) -> f32 {
        self.lines
            .iter()
            .max_by_key(|line| line.chars.len())
            .map_or(0.0, |line| line.size)
    }
}

/// A straight line parallel to a side of the page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rule {
    pub(crate) is_horizontal: bool,
    /// Position across the line: y of a horizontal one, x of a vertical one.
    pub(crate) at: f32,
    pub(crate) from: f32,
    pub(crate) to: f32,
    pub(crate) thickness: f32,
}

/// A painted rectangle thicker than a line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Panel {
    pub(crate) area: Rect,
    /// Color of the inside, or `None` for a frame.
    pub(crate) fill: Option<ColorRgba8>,
    pub(crate) seq: u32,
}

/// Lines and rectangles painted on the page.
#[derive(Debug, Clone, Default)]
pub(crate) struct Shapes {
    pub(crate) rules: Vec<Rule>,
    pub(crate) panels: Vec<Panel>,
}
