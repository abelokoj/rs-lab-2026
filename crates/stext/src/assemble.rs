//! Turns what the device collected into a finished page.

use std::sync::Arc;

use rupdf_core::{CancelToken, Cancelled, Rect};
use rupdf_display::StructureRole;
use rupdf_font::WritingMode;

use crate::letters::is_broken_word;
use crate::lines::{self, LineRules};
use crate::model::{StencilColor, has_same_look, matrix_bits};
use crate::order::{self, Part, Region};
use crate::raw::{RawBlock, RawChar, RawContent, RawLine, RawTable, Shapes};
use crate::tags::{Tags, structure_id};
use crate::{
    Block, BlockContent, Cell, ImageBlock, Line, ReadingOrder, StextOptions, StructureBlock, Style,
    Table, TextBlock, TextPage, TextRole, Tuning, blocks, decorate, table,
};

/// The content of a page in painting order.
#[derive(Debug)]
pub(crate) struct Content {
    pub(crate) chars: Vec<RawChar>,
    /// Images and vectors.
    pub(crate) blocks: Vec<RawBlock>,
    pub(crate) shapes: Shapes,
    pub(crate) tags: Tags,
}

/// Groups and orders the content, and adds it to a page that has everything else.
pub(crate) fn build(
    page: TextPage,
    content: Content,
    options: &StextOptions,
    cancel: &CancelToken,
) -> Result<TextPage, Cancelled> {
    let Content {
        chars,
        mut blocks,
        shapes,
        tags,
    } = content;
    let tuning = &options.tuning;
    let tags_decide = match options.reading_order {
        ReadingOrder::Automatic => is_tagged(&chars, &tags, tuning),
        ReadingOrder::Tags => true,
        ReadingOrder::Stream | ReadingOrder::Layout => false,
    };
    let has_tagged_tables = tags.has_tables();
    let rules = LineRules {
        options,
        tags: (tags_decide || options.structured || has_tagged_tables).then_some(&tags),
    };
    let mut lines = lines::build(&chars, rules, cancel)?;
    // The lines hold copies of everything that is still needed.
    drop(chars);
    if options.collect_styles {
        decorate::decorate(&mut lines, &shapes, tuning);
    }
    if options.table_hunt {
        let found = table::find(lines, &shapes.rules, Some(&tags), options, cancel)?;
        blocks.extend(found.tables);
        lines = found.rest;
    }
    cancel.check()?;
    let mut text = blocks::build(lines, tuning);
    if options.paragraph_break {
        text = blocks::split_paragraphs(text, tuning);
    }
    blocks.append(&mut text);
    cancel.check()?;
    let facts = order::Page {
        bounds: page.bounds,
        rules: &shapes.rules,
        tags: tags_decide.then_some(&tags),
        options,
    };
    let regions = order::arrange(blocks, &facts, cancel)?;
    let mut builder = Builder { page, options };
    builder.page.blocks = if options.structured {
        let items: Vec<(u32, Block)> = regions
            .into_iter()
            .flat_map(|region| region.blocks)
            .filter_map(|block| Some((block.node, builder.block(block)?)))
            .collect();
        nest(items, &tags)
    } else if options.segment {
        builder.segments(regions)
    } else {
        regions
            .into_iter()
            .flat_map(|region| region.blocks)
            .filter_map(|block| builder.block(block))
            .collect()
    };
    let mut page = builder.page;
    page.structure = tags.into_elements();
    Ok(page)
}

/// Returns `true` when most of the text that is not decoration has tags.
fn is_tagged(chars: &[RawChar], tags: &Tags, tuning: &Tuning) -> bool {
    let (mut tagged, mut all) = (0_usize, 0_usize);
    for run in chars.chunk_by(|a, b| a.node == b.node) {
        let node = run.first().map_or(0, |raw| raw.node);
        if tags.is_artifact(node) {
            continue;
        }
        all += run.len();
        if node != 0 {
            tagged += run.len();
        }
    }
    tagged > 0 && tagged as f32 >= tuning.tagged_share * all as f32
}

/// Moves blocks into the page's storage.
struct Builder<'page> {
    page: TextPage,
    options: &'page StextOptions,
}

impl Builder<'_> {
    fn block(&mut self, raw: RawBlock) -> Option<Block> {
        let content = match raw.content {
            RawContent::Text(text) => return self.text(&text.lines, text.role),
            RawContent::Image(image) => {
                if let Some(color) = image.stencil_color {
                    self.page.stencil_colors.push(StencilColor {
                        image_id: image.image.id(),
                        transform: matrix_bits(image.transform),
                        color,
                    });
                }
                BlockContent::Image(ImageBlock {
                    image: image.image,
                    transform: image.transform,
                    alternate: image.alternate,
                })
            }
            RawContent::Vector(vector) => BlockContent::Vector(vector),
            RawContent::Table(table) => BlockContent::Grid(self.table(table)),
        };
        Some(Block {
            bbox: raw.bbox,
            content,
        })
    }

    fn text(&mut self, lines: &[RawLine], role: TextRole) -> Option<Block> {
        let first = self.page.lines.len();
        let mut bbox = Rect::INVALID;
        for (index, line) in lines.iter().enumerate() {
            self.line(line, index == 0);
            bbox = bbox.enclose(line.bbox);
            let next = lines.get(index + 1).and_then(|next| next.letters().next());
            let is_broken = self.options.dehyphenate
                && next.is_some_and(|next| is_broken_word(line.letters(), next));
            if is_broken && let Some(hyphen) = self.page.chars.last_mut() {
                hyphen.style |= Style::LINE_HYPHEN;
            }
        }
        (self.page.lines.len() > first).then(|| Block {
            bbox,
            content: BlockContent::Text(TextBlock {
                lines: number(first)..number(self.page.lines.len()),
                role,
            }),
        })
    }

    fn line(&mut self, raw: &RawLine, starts_block: bool) {
        let mut is_first = true;
        let keeps_spans = self.options.preserve_spans;
        for part in raw
            .chars
            .chunk_by(|a, b| !keeps_spans || has_same_look(&a.ch, &b.ch))
        {
            let start = self.page.chars.len();
            self.page.chars.extend(part.iter().map(|raw| raw.ch));
            let bbox = if part.len() == raw.chars.len() {
                raw.bbox
            } else {
                part.iter().fold(Rect::INVALID, |area, raw| {
                    area.enclose(raw.ch.quad.bounds())
                })
            };
            self.page.lines.push(Line {
                chars: number(start)..number(self.page.chars.len()),
                bbox,
                direction: raw.frame.along,
                writing_mode: if raw.is_vertical {
                    WritingMode::Vertical
                } else {
                    WritingMode::Horizontal
                },
                size: if keeps_spans {
                    part.first().map_or(raw.size, |first| first.ch.size)
                } else {
                    raw.size
                },
                starts_block: starts_block && is_first,
                is_joined: !is_first,
            });
            is_first = false;
        }
    }

    fn table(&mut self, raw: RawTable) -> Table {
        let mut cells = Vec::with_capacity(raw.cells.len());
        for cell in raw.cells {
            let mut content = blocks::build(cell.lines, &self.options.tuning);
            let reading_pos = |block: &RawBlock| match &block.content {
                RawContent::Text(text) => text.lines.first().map_or(block.bbox.y0, |line| line.v),
                _ => block.bbox.y0,
            };
            content.sort_by(|a, b| reading_pos(a).total_cmp(&reading_pos(b)));
            cells.push(Cell {
                row: number(cell.row),
                column: number(cell.column),
                row_span: number(cell.row_span),
                column_span: number(cell.column_span),
                bbox: cell.bbox,
                blocks: content
                    .into_iter()
                    .filter_map(|block| self.block(block))
                    .collect(),
            });
        }
        Table {
            kind: raw.kind,
            column_edges: raw.column_edges,
            row_edges: raw.row_edges,
            header_rows: number(raw.header_rows),
            cells,
        }
    }

    /// Puts each part of the page into a block of its own.
    fn segments(&mut self, regions: Vec<Region>) -> Vec<Block> {
        let mut segments = Vec::with_capacity(regions.len());
        for (index, region) in regions.into_iter().enumerate() {
            let (role, name) = match region.part {
                Part::Header => (StructureRole::Artifact, "Header"),
                Part::Body => (StructureRole::Div, "Body"),
                Part::Sidebar => (StructureRole::Aside, "Sidebar"),
                Part::Footnotes => (StructureRole::FeNote, "Footnotes"),
                Part::Footer => (StructureRole::Artifact, "Footer"),
            };
            let children: Vec<Block> = region
                .blocks
                .into_iter()
                .filter_map(|block| self.block(block))
                .collect();
            segments.push(Block {
                bbox: children
                    .iter()
                    .fold(Rect::INVALID, |area, block| area.enclose(block.bbox)),
                content: BlockContent::Structure(StructureBlock {
                    role: Some(role),
                    name: Arc::from(name),
                    index: number(index),
                    id: None,
                    children,
                }),
            });
        }
        segments
    }
}

/// Converts an index of the page's storage, which the limit on characters keeps small.
fn number(index: usize) -> u32 {
    u32::try_from(index).unwrap_or(u32::MAX)
}

/// Blocks inside structure elements that are still open.
struct Nest<'page> {
    tags: &'page Tags,
    top: Vec<Block>,
    open: Vec<(u32, Vec<Block>)>,
}

/// Puts blocks into blocks for the structure elements around them.
fn nest(items: Vec<(u32, Block)>, tags: &Tags) -> Vec<Block> {
    let mut nest = Nest {
        tags,
        top: Vec::new(),
        open: Vec::new(),
    };
    for (node, block) in items {
        let path = tags.path(node);
        let common = nest
            .open
            .iter()
            .zip(&path)
            .take_while(|((open, _), node)| open == *node)
            .count();
        nest.close(common);
        nest.open
            .extend(path.iter().skip(common).map(|node| (*node, Vec::new())));
        nest.push(block);
    }
    nest.close(0);
    nest.top
}

impl Nest<'_> {
    fn push(&mut self, block: Block) {
        match self.open.last_mut() {
            Some((_, children)) => children.push(block),
            None => self.top.push(block),
        }
    }

    /// Finishes elements until `count` are left open.
    fn close(&mut self, count: usize) {
        while self.open.len() > count {
            let Some((node, children)) = self.open.pop() else {
                return;
            };
            let Some(element) = self.tags.element(node) else {
                continue;
            };
            let block = Block {
                bbox: children
                    .iter()
                    .fold(Rect::INVALID, |area, block| area.enclose(block.bbox)),
                content: BlockContent::Structure(StructureBlock {
                    role: element.role,
                    name: Arc::clone(&element.name),
                    index: element.index,
                    id: structure_id(node),
                    children,
                }),
            };
            self.push(block);
        }
    }
}
