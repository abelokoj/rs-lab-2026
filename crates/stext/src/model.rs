//! The extracted content of a page.

use std::num::{NonZeroU16, NonZeroU32};
use std::ops::Range;
use std::slice;
use std::sync::Arc;

use rupdf_core::{ColorRgba8, Matrix, Point, Quad, Rect};
use rupdf_display::{Image, MetatextKind, StructureRole, TextFont};
use rupdf_font::WritingMode;

use crate::Style;
use crate::frame::Frame;

/// Names a font of a [`TextPage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FontId(pub(crate) u16);

/// Names a language of a [`TextPage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanguageId(pub(crate) NonZeroU16);

/// Names a structure element of a [`TextPage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StructureId(pub(crate) NonZeroU32);

/// One character.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextChar {
    /// Unicode value.
    pub c: char,
    /// Position of the glyph origin, in page space.
    pub origin: Point,
    /// The area from the character's start to its end and from the font's top to its bottom.
    pub quad: Quad,
    /// Font size in points.
    pub size: f32,
    /// Color it is painted with.
    pub color: ColorRgba8,
    /// What it looks like.
    pub style: Style,
    /// Bidirectional level; odd levels read from right to left.
    pub bidi_level: u8,
    /// Font; see [`TextPage::font`].
    pub font: FontId,
    /// Language, if the document names it; see [`TextPage::language`].
    pub language: Option<LanguageId>,
    /// Innermost structure element that holds it; see [`TextPage::structure`].
    pub structure: Option<StructureId>,
}

/// A font used on a page.
#[derive(Debug, Clone)]
pub struct FontInfo {
    /// Name, or an empty string.
    pub name: String,
    /// Bold, italic, serif, and monospace.
    pub style: Style,
    /// Height of its text above the baseline, in em.
    pub ascent: f32,
    /// Depth of its text below the baseline, in em, as a negative number.
    pub descent: f32,
    /// The font itself.
    pub source: TextFont,
}

/// A line of text. Its characters are in reading order.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    /// Indexes into [`TextPage::chars`].
    pub chars: Range<u32>,
    /// Area of its characters.
    pub bbox: Rect,
    /// Unit vector from left to right along the line, or downward for vertical text.
    pub direction: Point,
    /// Whether the characters stand beside or below each other.
    pub writing_mode: WritingMode,
    /// Font size of most of its characters.
    pub size: f32,
    /// Whether this is the first line of a block.
    pub starts_block: bool,
    /// Whether it continues the line before it, from which only the style sets it apart.
    pub is_joined: bool,
}

impl Line {
    pub(crate) fn frame(&self) -> Frame {
        Frame {
            along: self.direction,
        }
    }

    pub(crate) fn is_vertical(&self) -> bool {
        self.writing_mode == WritingMode::Vertical
    }
}

/// A part of a page.
#[derive(Debug, Clone)]
pub struct Block {
    /// Area it covers.
    pub bbox: Rect,
    /// What it holds.
    pub content: BlockContent,
}

/// The content of a [`Block`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum BlockContent {
    /// Lines of text.
    Text(TextBlock),
    /// An image.
    Image(ImageBlock),
    /// A painted path.
    Vector(VectorBlock),
    /// Blocks that belong together.
    Structure(StructureBlock),
    /// A table.
    Grid(Table),
}

/// Lines that belong together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextBlock {
    /// Indexes into [`TextPage::lines`].
    pub lines: Range<u32>,
    /// The part it plays on the page.
    pub role: TextRole,
}

/// The part a block of text plays on its page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum TextRole {
    /// Ordinary text.
    #[default]
    Body,
    /// A heading, from level 1 to 6.
    Heading(u8),
    /// An item of a list.
    ListItem,
    /// The description of a figure or table.
    Caption,
    /// A footnote or endnote.
    Footnote,
    /// Text at the top of the page that is not part of its content.
    Header,
    /// Text at the bottom of the page that is not part of its content.
    Footer,
    /// Text beside the main text.
    Sidebar,
    /// Program code.
    Code,
}

impl TextRole {
    /// Returns a short name, without the level of a heading.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Body => "body",
            Self::Heading(_) => "heading",
            Self::ListItem => "list-item",
            Self::Caption => "caption",
            Self::Footnote => "footnote",
            Self::Header => "header",
            Self::Footer => "footer",
            Self::Sidebar => "sidebar",
            Self::Code => "code",
        }
    }
}

/// An image on the page.
#[derive(Debug, Clone)]
pub struct ImageBlock {
    /// The image.
    pub image: Image,
    /// Maps the unit square to page space.
    pub transform: Matrix,
    /// Description for readers who cannot see it.
    pub alternate: Option<Arc<str>>,
}

/// A painted path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VectorBlock {
    /// Whether the path was drawn along instead of filled.
    pub is_stroked: bool,
    /// Whether the path is one upright rectangle.
    pub is_rectangle: bool,
    /// Color it is painted with.
    pub color: ColorRgba8,
}

/// Blocks that belong to one structure element or part of the page.
#[derive(Debug, Clone)]
pub struct StructureBlock {
    /// Standard role, if it has one.
    pub role: Option<StructureRole>,
    /// Structure type in the document, or the name of a part found by segmentation.
    pub name: Arc<str>,
    /// Position of the element among its siblings.
    pub index: u32,
    /// The document's structure element; `None` for a part found by segmentation.
    pub id: Option<StructureId>,
    /// The blocks in it.
    pub children: Vec<Block>,
}

/// How the cells of a table were found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TableKind {
    /// By lines between both rows and columns.
    Ruled,
    /// By lines above and below the table, and by aligned text.
    PartlyRuled,
    /// By aligned text alone.
    Unruled,
}

/// A table.
#[derive(Debug, Clone)]
pub struct Table {
    /// How it was found.
    pub kind: TableKind,
    /// Horizontal positions of the column edges, one more than there are columns.
    pub column_edges: Vec<f32>,
    /// Vertical positions of the row edges, one more than there are rows.
    pub row_edges: Vec<f32>,
    /// Number of rows at the top that name the columns.
    pub header_rows: u32,
    /// Cells row by row. Places without a cell belong to a merged one.
    pub cells: Vec<Cell>,
}

impl Table {
    /// Returns the number of columns.
    #[must_use]
    pub fn columns(&self) -> usize {
        self.column_edges.len().saturating_sub(1)
    }

    /// Returns the number of rows.
    #[must_use]
    pub fn rows(&self) -> usize {
        self.row_edges.len().saturating_sub(1)
    }

    /// Returns the cell that covers a place, whether it starts there or not.
    #[must_use]
    pub fn cell(&self, row: usize, column: usize) -> Option<&Cell> {
        self.cells.iter().find(|cell| {
            let covers = |start: u32, span: u32, place: usize| {
                (start as usize..start as usize + span as usize).contains(&place)
            };
            covers(cell.row, cell.row_span, row) && covers(cell.column, cell.column_span, column)
        })
    }
}

/// A cell of a [`Table`].
#[derive(Debug, Clone)]
pub struct Cell {
    /// First row it covers.
    pub row: u32,
    /// First column it covers.
    pub column: u32,
    /// Number of rows it covers.
    pub row_span: u32,
    /// Number of columns it covers.
    pub column_span: u32,
    /// Area of the cell.
    pub bbox: Rect,
    /// What it holds.
    pub blocks: Vec<Block>,
}

/// A tagged structure element with content on the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructureElement {
    /// The element that holds it.
    pub parent: Option<StructureId>,
    /// Standard role, if it has one.
    pub role: Option<StructureRole>,
    /// Structure type as written in the document.
    pub name: Arc<str>,
    /// Position among its siblings.
    pub index: u32,
}

/// Text that describes content of the page.
#[derive(Debug, Clone, PartialEq)]
pub struct Metatext {
    /// What it describes.
    pub kind: MetatextKind,
    /// The description.
    pub text: Arc<str>,
    /// Area of the content, [`Rect::INVALID`] if it paints nothing.
    pub bbox: Rect,
}

/// Paint color recorded for a stencil [`ImageBlock`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StencilColor {
    pub(crate) image_id: usize,
    pub(crate) transform: [u32; 6],
    pub(crate) color: ColorRgba8,
}

pub(crate) fn matrix_bits(matrix: Matrix) -> [u32; 6] {
    [
        matrix.a.to_bits(),
        matrix.b.to_bits(),
        matrix.c.to_bits(),
        matrix.d.to_bits(),
        matrix.e.to_bits(),
        matrix.f.to_bits(),
    ]
}

/// The text of one page, with everything known about it.
///
/// A page never changes, so threads can share it. Characters and lines are stored once, in reading
/// order; blocks refer to them.
#[derive(Debug, Clone, Default)]
pub struct TextPage {
    pub(crate) bounds: Rect,
    pub(crate) blocks: Vec<Block>,
    pub(crate) lines: Vec<Line>,
    pub(crate) chars: Vec<TextChar>,
    pub(crate) fonts: Vec<FontInfo>,
    pub(crate) languages: Vec<Arc<str>>,
    pub(crate) structure: Vec<StructureElement>,
    pub(crate) metatext: Vec<Metatext>,
    pub(crate) warnings: Vec<String>,
    pub(crate) stencil_colors: Vec<StencilColor>,
}

impl TextPage {
    /// Returns the page area.
    #[must_use]
    pub const fn bounds(&self) -> Rect {
        self.bounds
    }

    /// Returns the outermost blocks in reading order.
    #[must_use]
    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// Returns every block in reading order, each one before the blocks in it.
    pub fn all_blocks(&self) -> impl Iterator<Item = &Block> {
        AllBlocks {
            open: vec![Siblings::Blocks(self.blocks.iter())],
        }
    }

    /// Returns every table in reading order.
    pub fn tables(&self) -> impl Iterator<Item = &Table> {
        self.all_blocks().filter_map(|block| match &block.content {
            BlockContent::Grid(table) => Some(table),
            _ => None,
        })
    }

    /// Returns every line in reading order.
    #[must_use]
    pub fn lines(&self) -> &[Line] {
        &self.lines
    }

    /// Returns the lines of a block of text.
    #[must_use]
    pub fn block_lines(&self, block: &TextBlock) -> &[Line] {
        self.lines.get(indexes(&block.lines)).unwrap_or_default()
    }

    /// Returns every character in reading order.
    #[must_use]
    pub fn chars(&self) -> &[TextChar] {
        &self.chars
    }

    /// Returns the characters of a line.
    #[must_use]
    pub fn line_chars(&self, line: &Line) -> &[TextChar] {
        self.chars.get(indexes(&line.chars)).unwrap_or_default()
    }

    /// Returns the text of a line.
    #[must_use]
    pub fn line_text(&self, line: &Line) -> String {
        self.line_chars(line).iter().map(|ch| ch.c).collect()
    }

    /// Returns the words of a line as ranges of characters.
    ///
    /// Words end at white space, and where a script written without spaces starts or ends.
    pub fn words(&self, line: &Line) -> impl Iterator<Item = Range<u32>> {
        let is_space = |ch: &TextChar| ch.c.is_whitespace();
        split_ranges(self.line_chars(line), line.chars.start, move |a, b| {
            is_space(a) != is_space(b)
                || crate::letters::is_ideographic(a.c) != crate::letters::is_ideographic(b.c)
        })
        .filter(move |word| {
            self.chars
                .get(word.start as usize)
                .is_some_and(|ch| !is_space(ch))
        })
    }

    /// Returns the parts of a line that share font, size, color, and style, as ranges of
    /// characters.
    pub fn spans(&self, line: &Line) -> impl Iterator<Item = Range<u32>> {
        split_ranges(self.line_chars(line), line.chars.start, |a, b| {
            !has_same_look(a, b)
        })
    }

    /// Returns the index of the line that holds a character.
    #[must_use]
    pub fn line_of(&self, char_index: u32) -> Option<usize> {
        let index = self
            .lines
            .partition_point(|line| line.chars.end <= char_index);
        self.lines
            .get(index)
            .is_some_and(|line| line.chars.contains(&char_index))
            .then_some(index)
    }

    /// Returns a font of this page.
    #[must_use]
    pub fn font(&self, id: FontId) -> Option<&FontInfo> {
        self.fonts.get(usize::from(id.0))
    }

    /// Returns every font of this page.
    #[must_use]
    pub fn fonts(&self) -> &[FontInfo] {
        &self.fonts
    }

    /// Returns the BCP 47 tag of a language of this page.
    #[must_use]
    pub fn language(&self, id: LanguageId) -> Option<&str> {
        self.languages
            .get(usize::from(id.0.get()) - 1)
            .map(AsRef::as_ref)
    }

    /// Returns a structure element of this page.
    #[must_use]
    pub fn structure(&self, id: StructureId) -> Option<&StructureElement> {
        self.structure.get(id.0.get() as usize - 1)
    }

    /// Returns the descriptions of the page's content, in the order in which they end.
    #[must_use]
    pub fn metatext(&self) -> &[Metatext] {
        &self.metatext
    }

    /// Returns what went wrong during extraction.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Returns the paint color of a stencil image block, if one was recorded.
    pub(crate) fn stencil_color(&self, block: &ImageBlock) -> Option<ColorRgba8> {
        let id = block.image.id();
        let transform = matrix_bits(block.transform);
        self.stencil_colors
            .iter()
            .find(|entry| entry.image_id == id && entry.transform == transform)
            .map(|entry| entry.color)
    }
}

/// Converts a stored range for use as an index.
pub(crate) const fn indexes(range: &Range<u32>) -> Range<usize> {
    range.start as usize..range.end as usize
}

/// Returns `true` when two characters differ in nothing a reader sees but their shape.
pub(crate) fn has_same_look(a: &TextChar, b: &TextChar) -> bool {
    /// Properties that do not set a span apart.
    const IGNORED: Style = Style::SYNTHETIC;
    a.font == b.font
        && a.color == b.color
        && (a.size - b.size).abs() <= 0.01 * a.size
        && a.style.without(IGNORED) == b.style.without(IGNORED)
}

/// Splits characters wherever `is_boundary` holds between two neighbors.
fn split_ranges<'page>(
    chars: &'page [TextChar],
    first: u32,
    is_boundary: impl Fn(&TextChar, &TextChar) -> bool + 'page,
) -> impl Iterator<Item = Range<u32>> + 'page {
    let mut start = first;
    chars
        .chunk_by(move |a, b| !is_boundary(a, b))
        .map(move |part| {
            // Page indexes fit in 32 bits, so the length of a part does too.
            let range = start..start + part.len() as u32;
            start = range.end;
            range
        })
}

/// Blocks that are still to be visited at one level.
enum Siblings<'page> {
    Blocks(slice::Iter<'page, Block>),
    Cells(slice::Iter<'page, Cell>),
}

/// Visits blocks depth first.
struct AllBlocks<'page> {
    open: Vec<Siblings<'page>>,
}

impl<'page> Iterator for AllBlocks<'page> {
    type Item = &'page Block;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.open.last_mut()? {
                Siblings::Blocks(blocks) => {
                    let Some(block) = blocks.next() else {
                        self.open.pop();
                        continue;
                    };
                    match &block.content {
                        BlockContent::Structure(structure) => {
                            self.open.push(Siblings::Blocks(structure.children.iter()));
                        }
                        BlockContent::Grid(table) => {
                            self.open.push(Siblings::Cells(table.cells.iter()));
                        }
                        BlockContent::Text(_)
                        | BlockContent::Image(_)
                        | BlockContent::Vector(_) => {}
                    }
                    return Some(block);
                }
                Siblings::Cells(cells) => match cells.next() {
                    Some(cell) => self.open.push(Siblings::Blocks(cell.blocks.iter())),
                    None => {
                        self.open.pop();
                    }
                },
            }
        }
    }
}
