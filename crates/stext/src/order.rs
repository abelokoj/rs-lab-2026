//! Puts the blocks of a page in reading order and finds the part each one plays.

use std::collections::{BTreeMap, BTreeSet};

use rupdf_core::{CancelToken, Cancelled, Rect};

use crate::cover::{Cover, Span};
use crate::frame::shared;
use crate::letters::list_marker;
use crate::raw::{RawBlock, RawContent, RawText, Rule};
use crate::tags::Tags;
use crate::{ReadingOrder, StextOptions, Style, TextRole, Tuning};

/// Greatest number of times an area is divided into smaller ones.
const MAX_DEPTH: usize = 64;
/// Pages with more blocks than this get no search for footnotes, which compares all of them.
const MAX_COMPARED: usize = 4096;
/// Footnotes start below this share of the page height.
const FOOTNOTE_TOP: f32 = 0.4;
/// Share of the page width that the line above footnotes covers at most.
const FOOTNOTE_RULE_WIDTH: f32 = 0.6;
/// Lowest heading level.
const MAX_LEVEL: u8 = 6;

/// A part of the page whose blocks belong together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Header,
    Body,
    Sidebar,
    Footnotes,
    Footer,
}

/// Blocks in reading order.
#[derive(Debug)]
pub(crate) struct Region {
    pub(crate) part: Part,
    pub(crate) blocks: Vec<RawBlock>,
}

/// Facts about the page that ordering needs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Page<'page> {
    pub(crate) bounds: Rect,
    pub(crate) rules: &'page [Rule],
    /// Structure elements, if they decide the order.
    pub(crate) tags: Option<&'page Tags>,
    pub(crate) options: &'page StextOptions,
}

/// A block during ordering.
#[derive(Debug, Clone, Copy)]
struct Slot {
    index: usize,
    area: Rect,
    /// Number of lines, and the sum of their widths in em.
    lines: usize,
    width: f32,
    size: f32,
    is_image: bool,
    node: u32,
    seq: u32,
    part: Part,
}

/// Orders the blocks of a page.
pub(crate) fn arrange(
    blocks: Vec<RawBlock>,
    page: &Page<'_>,
    cancel: &CancelToken,
) -> Result<Vec<Region>, Cancelled> {
    let tuning = &page.options.tuning;
    let (vectors, blocks): (Vec<RawBlock>, Vec<RawBlock>) = blocks
        .into_iter()
        .partition(|block| matches!(block.content, RawContent::Vector(_)));
    let body_size = body_size(&blocks);
    let mut slots: Vec<Slot> = blocks
        .iter()
        .enumerate()
        .map(|(index, block)| slot(index, block, body_size, tuning))
        .collect();
    let order = if page.options.reading_order == ReadingOrder::Stream {
        slots.sort_by_key(|slot| slot.seq);
        vec![(Part::Body, slots)]
    } else {
        find_margins(&mut slots, page, body_size);
        if page.tags.is_none() && slots.len() <= MAX_COMPARED {
            find_footnotes(&mut slots, &blocks, page, body_size);
        }
        let layout = Layout {
            size: body_size,
            is_rtl: reads_from_the_right(&blocks),
            tuning,
        };
        layout.sort_page(&slots, page, cancel)?
    };
    let mut waiting: Vec<Option<RawBlock>> = blocks.into_iter().map(Some).collect();
    let mut regions: Vec<Region> = order
        .into_iter()
        .map(|(part, slots)| Region {
            part,
            blocks: slots
                .iter()
                .filter_map(|slot| waiting.get_mut(slot.index)?.take())
                .collect(),
        })
        .filter(|region| !region.blocks.is_empty())
        .collect();
    set_roles(&mut regions, page.tags, body_size, tuning);
    insert_vectors(&mut regions, vectors);
    Ok(regions)
}

fn slot(index: usize, block: &RawBlock, body_size: f32, tuning: &Tuning) -> Slot {
    let across = |size: f32| {
        if size > 0.0 {
            block.bbox.width() / size
        } else {
            0.0
        }
    };
    let (lines, width, size) = match &block.content {
        RawContent::Text(text) => {
            let size = text.size();
            let width = text
                .lines
                .iter()
                .map(|line| {
                    if line.is_level() {
                        line.width_in_em()
                    } else {
                        across(size)
                    }
                })
                .sum();
            (text.lines.len(), width, size)
        }
        RawContent::Table(table) => {
            let rows = table.row_edges.len().max(tuning.column_min_lines);
            (rows, rows as f32 * across(body_size), body_size)
        }
        RawContent::Image(_) | RawContent::Vector(_) => {
            let lines = tuning.column_min_lines;
            (lines, lines as f32 * across(body_size), body_size)
        }
    };
    Slot {
        index,
        area: block.bbox,
        lines,
        width,
        size,
        is_image: matches!(block.content, RawContent::Image(_)),
        node: block.node,
        seq: block.seq,
        part: Part::Body,
    }
}

/// Font sizes that differ by less than half a point count as one.
fn size_key(size: f32) -> i32 {
    (size * 2.0).round() as i32
}

/// Returns the font size of most of the text.
fn body_size(blocks: &[RawBlock]) -> f32 {
    // Number of characters of each size, and one exact size.
    let mut sizes: BTreeMap<i32, (usize, f32)> = BTreeMap::new();
    let lines = blocks
        .iter()
        .filter_map(RawBlock::as_text)
        .flat_map(|text| &text.lines);
    for line in lines {
        let entry = sizes.entry(size_key(line.size)).or_insert((0, line.size));
        entry.0 += line.chars.len();
    }
    sizes
        .values()
        .max_by_key(|(count, _)| *count)
        .map_or(10.0, |(_, size)| *size)
}

/// Returns `true` for pages of right-to-left text, and of vertical text, whose lines follow each
/// other to the left.
fn reads_from_the_right(blocks: &[RawBlock]) -> bool {
    let (mut right, mut left) = (0, 0);
    let lines = blocks
        .iter()
        .filter_map(RawBlock::as_text)
        .flat_map(|text| &text.lines);
    for line in lines {
        if line.is_rtl || line.is_vertical {
            right += line.chars.len();
        } else {
            left += line.chars.len();
        }
    }
    right > left
}

/// Marks the topmost and lowest rows of small text that stand apart from the rest.
fn find_margins(slots: &mut [Slot], page: &Page<'_>, body_size: f32) {
    let tuning = &page.options.tuning;
    let band = tuning.margin_band * page.bounds.height();
    for part in [Part::Header, Part::Footer] {
        // Distances from the edge of the page at which a block starts and ends.
        let from_edge = |slot: &Slot| match part {
            Part::Footer => (page.bounds.y1 - slot.area.y1, page.bounds.y1 - slot.area.y0),
            _ => (slot.area.y0 - page.bounds.y0, slot.area.y1 - page.bounds.y0),
        };
        let is_candidate = |slot: &Slot| {
            let is_content = page
                .tags
                .is_some_and(|tags| slot.node != 0 && !tags.is_artifact(slot.node));
            !slot.is_image
                && !is_content
                && slot.part == Part::Body
                && slot.lines <= tuning.margin_lines
                && slot.size <= tuning.heading_size * body_size
                && from_edge(slot).1 <= band
        };
        let Some(row_end) = slots
            .iter()
            .filter(|slot| is_candidate(slot))
            .map(from_edge)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, end)| end)
        else {
            continue;
        };
        let is_in_row = |slot: &Slot| is_candidate(slot) && from_edge(slot).0 < row_end;
        let others = slots
            .iter()
            .filter(|slot| !is_in_row(slot) && !is_background(slot, page))
            .map(|slot| from_edge(slot).0)
            .fold(f32::INFINITY, f32::min);
        if others.is_finite() && others - row_end >= tuning.margin_gap * body_size {
            let row: Vec<bool> = slots.iter().map(is_in_row).collect();
            for (slot, is_in_row) in slots.iter_mut().zip(row) {
                if is_in_row {
                    slot.part = part;
                }
            }
        }
    }
}

/// Returns `true` for images that lie behind the page.
fn is_background(slot: &Slot, page: &Page<'_>) -> bool {
    let page_area = page.bounds.width() * page.bounds.height();
    let area = slot.area.width() * slot.area.height();
    slot.is_image && page_area > 0.0 && area > page.options.tuning.background_area * page_area
}

/// Marks small text at the bottom of the page that starts with a mark or below a short line.
fn find_footnotes(slots: &mut [Slot], blocks: &[RawBlock], page: &Page<'_>, body_size: f32) {
    let tuning = &page.options.tuning;
    let top = page.bounds.y0 + FOOTNOTE_TOP * page.bounds.height();
    let widest = FOOTNOTE_RULE_WIDTH * page.bounds.width();
    let mut rules: Vec<&Rule> = page
        .rules
        .iter()
        .filter(|rule| rule.is_horizontal && rule.to - rule.from <= widest)
        .collect();
    rules.sort_by(|a, b| a.at.total_cmp(&b.at));
    let sides = |slot: &Slot| (slot.area.x0, slot.area.x1);
    let is_small = |slot: &Slot| {
        blocks
            .get(slot.index)
            .is_some_and(|block| block.as_text().is_some())
            && slot.size <= tuning.footnote_size * body_size
    };
    let is_below_rule = |slot: &Slot| {
        let from = slot.area.y0 - tuning.footnote_rule_distance * slot.size;
        let to = slot.area.y0 + 0.3 * slot.size;
        rules
            .iter()
            .skip(rules.partition_point(|rule| rule.at < from))
            .take_while(|rule| rule.at <= to)
            .take(MAX_COMPARED)
            .any(|rule| shared((rule.from, rule.to), sides(slot)) > 0.0)
    };
    let mut candidates: Vec<Slot> = slots
        .iter()
        .filter(|slot| slot.part == Part::Body && slot.area.y0 >= top && is_small(slot))
        .copied()
        .collect();
    candidates.sort_by(|a, b| a.area.y0.total_cmp(&b.area.y0));
    let mut found: Vec<Slot> = Vec::new();
    for slot in candidates {
        let has_content_below = slots.iter().any(|other| {
            other.part == Part::Body
                && other.area.y0 > slot.area.y0
                && !is_small(other)
                && shared(sides(other), sides(&slot)) > 0.0
        });
        let continues = found
            .iter()
            .any(|note| shared(sides(note), sides(&slot)) > 0.0);
        let has_mark = blocks
            .get(slot.index)
            .and_then(RawBlock::as_text)
            .is_some_and(starts_with_mark);
        if !has_content_below && (continues || has_mark || is_below_rule(&slot)) {
            found.push(slot);
        }
    }
    for note in found {
        if let Some(slot) = slots.get_mut(note.index) {
            slot.part = Part::Footnotes;
        }
    }
}

/// Returns `true` for text that starts with a raised number or a symbol used for footnotes.
fn starts_with_mark(text: &RawText) -> bool {
    /// Digits a footnote number has at most.
    const MAX_DIGITS: usize = 3;
    let Some(line) = text.lines.first() else {
        return false;
    };
    let Some(first) = line.chars.first() else {
        return false;
    };
    let digits = line.letters().take_while(char::is_ascii_digit).count();
    first.ch.style.contains(Style::SUPERSCRIPT)
        || matches!(
            first.ch.c,
            '*' | '\u{2020}' | '\u{2021}' | '\u{A7}' | '\u{B6}'
        )
        || ((1..=MAX_DIGITS).contains(&digits)
            && line.letters().nth(digits).is_some_and(char::is_whitespace))
        || list_marker(line.letters()).is_some()
}

/// Bands of the page that share their columns.
struct Group {
    slots: Vec<Slot>,
    cover: Cover,
    /// Whether text stands side by side.
    has_columns: bool,
}

/// Finds the order from the places of the blocks.
struct Layout<'page> {
    /// Size of the body text.
    size: f32,
    is_rtl: bool,
    tuning: &'page Tuning,
}

type Parts = Vec<(Part, Vec<Slot>)>;

impl Layout<'_> {
    fn sort_page(
        &self,
        slots: &[Slot],
        page: &Page<'_>,
        cancel: &CancelToken,
    ) -> Result<Parts, Cancelled> {
        let of_part = |part: Part| -> Vec<Slot> {
            slots
                .iter()
                .filter(|slot| slot.part == part && !is_background(slot, page))
                .copied()
                .collect()
        };
        let mut body = Vec::new();
        self.divide(of_part(Part::Body), 0, &mut body, cancel)?;
        if let Some(tags) = page.tags {
            let mut slots: Vec<Slot> = body.into_iter().flat_map(|(_, slots)| slots).collect();
            // The sort is stable, so parts of one element stay in the order found above.
            slots.sort_by_key(|slot| {
                let is_extra = slot.node == 0 || tags.is_artifact(slot.node);
                (is_extra, if is_extra { 0 } else { tags.rank(slot.node) })
            });
            body = vec![(Part::Body, slots)];
        }
        let mut notes = Vec::new();
        self.divide(of_part(Part::Footnotes), 0, &mut notes, cancel)?;
        let notes = notes.into_iter().flat_map(|(_, slots)| slots).collect();
        let behind = slots
            .iter()
            .filter(|slot| is_background(slot, page))
            .copied()
            .collect();
        let mut parts = vec![
            (Part::Body, behind),
            (Part::Header, self.sort_rows(of_part(Part::Header))),
        ];
        parts.append(&mut body);
        parts.push((Part::Footnotes, notes));
        parts.push((Part::Footer, self.sort_rows(of_part(Part::Footer))));
        Ok(parts)
    }

    /// Splits an area into bands, and bands into columns, until only single columns are left.
    fn divide(
        &self,
        slots: Vec<Slot>,
        depth: usize,
        parts: &mut Parts,
        cancel: &CancelToken,
    ) -> Result<(), Cancelled> {
        for group in self.groups(slots, cancel)? {
            let columns = if group.has_columns && depth < MAX_DEPTH {
                self.columns(&group.cover)
            } else {
                Vec::new()
            };
            if columns.len() < 2 {
                parts.push((Part::Body, self.sort_rows(group.slots)));
                continue;
            }
            let width = |column: &Span| column.end - column.start;
            let widest = columns.iter().map(width).fold(0.0, f32::max);
            let mut members: Vec<(Span, Vec<Slot>)> = columns
                .into_iter()
                .map(|column| (column, Vec::new()))
                .collect();
            for slot in group.slots {
                let center = f32::midpoint(slot.area.x0, slot.area.x1);
                let index = members
                    .partition_point(|(column, _)| column.end < center)
                    .min(members.len() - 1);
                if let Some((_, column)) = members.get_mut(index) {
                    column.push(slot);
                }
            }
            if self.is_rtl {
                members.reverse();
            }
            let (main, side): (Vec<_>, Vec<_>) = members
                .into_iter()
                .partition(|(column, _)| width(column) > self.tuning.sidebar_width * widest);
            for (_, slots) in main {
                self.divide(slots, depth + 1, parts, cancel)?;
            }
            for (_, slots) in side {
                parts.push((Part::Sidebar, self.sort_rows(slots)));
            }
        }
        Ok(())
    }

    fn min_gap(&self) -> f32 {
        self.tuning.column_gap * self.size
    }

    fn cover(&self, slots: &[Slot]) -> Cover {
        let mut cover = Cover::default();
        for slot in slots {
            let span = Span {
                start: slot.area.x0,
                end: slot.area.x1,
                lines: slot.lines,
                width: slot.width,
            };
            cover.add(span, self.min_gap());
        }
        cover
    }

    fn columns(&self, cover: &Cover) -> Vec<Span> {
        cover.columns(|span| {
            span.lines >= self.tuning.column_min_lines
                && span.line_width() >= self.tuning.column_min_width
        })
    }

    /// Joins neighboring bands as long as the gaps between their columns stay open.
    fn groups(&self, slots: Vec<Slot>, cancel: &CancelToken) -> Result<Vec<Group>, Cancelled> {
        let mut groups: Vec<Group> = Vec::new();
        for band in self.bands(slots) {
            cancel.check()?;
            let cover = self.cover(&band);
            let next = Group {
                has_columns: self.columns(&cover).len() >= 2,
                slots: band,
                cover,
            };
            let joined = groups.last().and_then(|last| self.join(last, &next));
            match (groups.last_mut(), joined) {
                (Some(last), Some(cover)) => {
                    last.cover = cover;
                    last.has_columns |= next.has_columns;
                    last.slots.extend(next.slots);
                }
                _ => groups.push(next),
            }
        }
        Ok(groups)
    }

    /// Returns the common cover of two groups if they share their columns.
    fn join(&self, last: &Group, next: &Group) -> Option<Cover> {
        let cover = last.cover.union(&next.cover, self.min_gap());
        if !last.has_columns && !next.has_columns {
            return Some(cover);
        }
        // Lines that are set apart from each other, as in a letterhead, start no columns.
        let can_start = last.has_columns || last.cover.spans().len() == 1;
        (can_start && self.columns(&cover).len() >= 2).then_some(cover)
    }

    /// Splits blocks wherever a horizontal line passes between them.
    fn bands(&self, mut slots: Vec<Slot>) -> Vec<Vec<Slot>> {
        slots.sort_by(|a, b| a.area.y0.total_cmp(&b.area.y0));
        let mut bands: Vec<Vec<Slot>> = Vec::new();
        let mut bottom = f32::NEG_INFINITY;
        for slot in slots {
            let is_below = slot.area.y0 >= bottom - self.tuning.band_overlap * slot.size;
            bottom = bottom.max(slot.area.y1);
            match bands.last_mut() {
                Some(band) if !is_below => band.push(slot),
                _ => bands.push(vec![slot]),
            }
        }
        bands
    }

    /// Orders blocks of one column: from top to bottom, and side by side along the line.
    fn sort_rows(&self, mut slots: Vec<Slot>) -> Vec<Slot> {
        slots.sort_by(|a, b| a.area.y0.total_cmp(&b.area.y0));
        let mut sorted = Vec::with_capacity(slots.len());
        let mut row: Vec<Slot> = Vec::new();
        // Extent of the first block of the row.
        let mut extent = (0.0, 0.0);
        for slot in slots {
            let own = (slot.area.y0, slot.area.y1);
            let smaller = slot.area.height().min(extent.1 - extent.0);
            if row.is_empty() || shared(extent, own) < 0.5 * smaller || smaller <= 0.0 {
                self.finish_row(&mut row, &mut sorted);
                extent = own;
            }
            row.push(slot);
        }
        self.finish_row(&mut row, &mut sorted);
        sorted
    }

    /// Moves a row, which is sorted from top to bottom, to the end of `sorted`.
    fn finish_row(&self, row: &mut Vec<Slot>, sorted: &mut Vec<Slot>) {
        if row.len() > 1 {
            let mut cover = Cover::default();
            for slot in row.iter() {
                cover.add(Span::new(slot.area.x0, slot.area.x1), 0.0);
            }
            let count = cover.spans().len();
            row.sort_by_key(|slot| {
                let stack = cover
                    .spans()
                    .partition_point(|span| span.end < slot.area.x1);
                if self.is_rtl {
                    count - stack.min(count)
                } else {
                    stack
                }
            });
        }
        sorted.append(row);
    }
}

/// Decides for each block of text what it is.
fn set_roles(regions: &mut [Region], tags: Option<&Tags>, body_size: f32, tuning: &Tuning) {
    let is_large = |text: &RawText| {
        text.lines.len() <= tuning.heading_lines && text.size() >= tuning.heading_size * body_size
    };
    let bodies = || {
        regions
            .iter()
            .filter(|region| region.part == Part::Body)
            .flat_map(|region| &region.blocks)
            .filter_map(RawBlock::as_text)
    };
    let sizes: BTreeSet<i32> = bodies()
        .filter(|text| is_large(text))
        .map(|text| size_key(text.size()))
        .collect();
    let (heavy, all) = bodies()
        .flat_map(|text| &text.lines)
        .fold((0, 0), |(heavy, all), line| {
            let count = line.chars.len();
            (heavy + if line.is_bold() { count } else { 0 }, all + count)
        });
    let bold_is_rare = 2 * heavy < all;
    // Level 1 is the largest size.
    let level = |size: f32| {
        let larger = sizes.range(size_key(size) + 1..).count();
        u8::try_from(larger + 1).map_or(MAX_LEVEL, |level| level.min(MAX_LEVEL))
    };
    let role_of = |part: Part, node: u32, text: &RawText| {
        let tagged = tags.and_then(|tags| tags.text_role(node));
        match part {
            Part::Header => TextRole::Header,
            Part::Footer => TextRole::Footer,
            Part::Footnotes => TextRole::Footnote,
            Part::Sidebar => TextRole::Sidebar,
            Part::Body if tagged.is_some() => tagged.unwrap_or_default(),
            // The tags say that it is ordinary text.
            Part::Body if tags.is_some() && node != 0 => TextRole::Body,
            Part::Body if is_large(text) => TextRole::Heading(level(text.size())),
            Part::Body if bold_is_rare && is_bold_heading(text, tuning) => {
                TextRole::Heading(level(0.0))
            }
            Part::Body => plain_role(text),
        }
    };
    for region in regions.iter_mut() {
        for block in &mut region.blocks {
            let node = block.node;
            if let Some(text) = block.as_text_mut() {
                text.role = role_of(region.part, node, text);
            }
        }
    }
}

/// Returns `true` for a few bold lines that do not end like a sentence.
fn is_bold_heading(text: &RawText, tuning: &Tuning) -> bool {
    text.lines.len() <= tuning.heading_lines
        && text.lines.iter().all(|line| line.is_bold())
        && text
            .lines
            .last()
            .and_then(|line| line.letters().next_back())
            .is_some_and(|last| !matches!(last, '.' | ',' | ':' | ';'))
}

/// Returns the role of text that is no heading, from how it starts and its font.
fn plain_role(text: &RawText) -> TextRole {
    /// Letters read to recognize a caption.
    const LONGEST_START: usize = 16;
    let Some(first) = text.lines.first() else {
        return TextRole::Body;
    };
    let start: String = first.letters().take(LONGEST_START).collect();
    let mut words = start.split_whitespace();
    let is_label = words.next().is_some_and(|word| {
        ["figure", "fig.", "table", "listing", "chart", "plate"]
            .iter()
            .any(|label| word.eq_ignore_ascii_case(label))
    });
    if is_label
        && words
            .next()
            .is_some_and(|word| word.starts_with(|c: char| c.is_ascii_digit()))
    {
        return TextRole::Caption;
    }
    let is_code = text
        .lines
        .iter()
        .flat_map(|line| &line.chars)
        .all(|raw| raw.ch.style.contains(Style::MONOSPACE));
    if is_code {
        TextRole::Code
    } else if list_marker(first.letters()).is_some() {
        TextRole::ListItem
    } else {
        TextRole::Body
    }
}

/// Puts each vector before the first block that was painted after it.
fn insert_vectors(regions: &mut Vec<Region>, vectors: Vec<RawBlock>) {
    if vectors.is_empty() {
        return;
    }
    if regions.is_empty() {
        regions.push(Region {
            part: Part::Body,
            blocks: Vec::new(),
        });
    }
    // The greatest number up to each block, which grows from block to block.
    let mut latest = Vec::new();
    for block in regions.iter().flat_map(|region| &region.blocks) {
        latest.push(block.seq.max(latest.last().copied().unwrap_or(0)));
    }
    let mut vectors: Vec<(usize, RawBlock)> = vectors
        .into_iter()
        .map(|vector| (latest.partition_point(|seq| *seq <= vector.seq), vector))
        .collect();
    vectors.sort_by_key(|(place, vector)| (*place, vector.seq));
    let mut vectors = vectors.into_iter().peekable();
    let mut place = 0;
    for region in regions.iter_mut() {
        let blocks = std::mem::take(&mut region.blocks);
        for block in blocks {
            while let Some((_, vector)) = vectors.next_if(|(before, _)| *before <= place) {
                region.blocks.push(vector);
            }
            region.blocks.push(block);
            place += 1;
        }
    }
    if let Some(last) = regions.last_mut() {
        last.blocks.extend(vectors.map(|(_, vector)| vector));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VectorBlock;
    use rupdf_core::ColorRgba8;

    const PAGE: Rect = Rect {
        x0: 0.0,
        y0: 0.0,
        x1: 600.0,
        y1: 800.0,
    };

    /// Makes a slot of body text whose lines are 12 points high.
    fn text_slot(index: usize, x0: f32, y0: f32, x1: f32, y1: f32) -> Slot {
        let lines = ((y1 - y0) / 12.0).round().max(1.0);
        Slot {
            index,
            area: Rect::new(x0, y0, x1, y1),
            lines: lines as usize,
            width: lines * (x1 - x0) / 10.0,
            size: 10.0,
            is_image: false,
            node: 0,
            seq: index as u32,
            part: Part::Body,
        }
    }

    fn order(slots: &[Slot], is_rtl: bool) -> Vec<(Part, Vec<usize>)> {
        let options = StextOptions::default();
        let page = Page {
            bounds: PAGE,
            rules: &[],
            tags: None,
            options: &options,
        };
        let layout = Layout {
            size: 10.0,
            is_rtl,
            tuning: &options.tuning,
        };
        layout
            .sort_page(slots, &page, &CancelToken::new())
            .expect("not cancelled")
            .into_iter()
            .filter(|(_, slots)| !slots.is_empty())
            .map(|(part, slots)| (part, slots.iter().map(|slot| slot.index).collect()))
            .collect()
    }

    #[test]
    fn columns_are_read_one_after_another() {
        // A title, two columns whose blocks are staggered, and a full line below them.
        let slots = [
            text_slot(0, 50.0, 50.0, 550.0, 74.0),
            text_slot(1, 310.0, 100.0, 550.0, 250.0),
            text_slot(2, 50.0, 100.0, 290.0, 300.0),
            text_slot(3, 50.0, 312.0, 290.0, 500.0),
            text_slot(4, 310.0, 262.0, 550.0, 500.0),
            text_slot(5, 50.0, 520.0, 550.0, 560.0),
        ];
        assert_eq!(
            order(&slots, false),
            [
                (Part::Body, vec![0]),
                (Part::Body, vec![2, 3]),
                (Part::Body, vec![1, 4]),
                (Part::Body, vec![5]),
            ]
        );
        let flat: Vec<usize> = order(&slots, true).into_iter().flat_map(|p| p.1).collect();
        assert_eq!(flat, [0, 1, 4, 2, 3, 5]);
    }

    #[test]
    fn narrow_columns_are_sidebars() {
        let slots = [
            text_slot(0, 50.0, 100.0, 170.0, 300.0),
            text_slot(1, 200.0, 100.0, 550.0, 500.0),
        ];
        assert_eq!(
            order(&slots, false),
            [(Part::Body, vec![1]), (Part::Sidebar, vec![0])]
        );
    }

    #[test]
    fn a_letterhead_is_read_from_top_to_bottom() {
        let slots = [
            text_slot(0, 400.0, 50.0, 550.0, 62.0),
            text_slot(1, 50.0, 100.0, 200.0, 136.0),
            text_slot(2, 50.0, 150.0, 550.0, 500.0),
        ];
        assert_eq!(order(&slots, false), [(Part::Body, vec![0, 1, 2])]);
    }

    #[test]
    fn page_numbers_and_running_titles_are_margins() {
        let options = StextOptions::default();
        let page = Page {
            bounds: PAGE,
            rules: &[],
            tags: None,
            options: &options,
        };
        let mut slots = [
            text_slot(0, 50.0, 30.0, 200.0, 42.0),
            text_slot(1, 50.0, 100.0, 550.0, 700.0),
            text_slot(2, 290.0, 760.0, 310.0, 772.0),
        ];
        find_margins(&mut slots, &page, 10.0);
        let parts: Vec<Part> = slots.iter().map(|slot| slot.part).collect();
        assert_eq!(parts, [Part::Header, Part::Body, Part::Footer]);
        // Without other content there is nothing to stand apart from.
        let mut alone = [text_slot(0, 50.0, 30.0, 200.0, 42.0)];
        find_margins(&mut alone, &page, 10.0);
        assert_eq!(alone[0].part, Part::Body);
    }

    #[test]
    fn vectors_keep_their_place_in_painting_order() {
        let block = |seq: u32, is_stroked: bool| RawBlock {
            content: RawContent::Vector(VectorBlock {
                is_stroked,
                is_rectangle: false,
                color: ColorRgba8::BLACK,
            }),
            bbox: PAGE,
            node: 0,
            seq,
        };
        let mut regions = vec![
            Region {
                part: Part::Body,
                blocks: vec![block(4, false), block(2, false)],
            },
            Region {
                part: Part::Footer,
                blocks: vec![block(8, false)],
            },
        ];
        insert_vectors(
            &mut regions,
            vec![block(9, true), block(1, true), block(5, true)],
        );
        let order: Vec<Vec<u32>> = regions
            .iter()
            .map(|region| region.blocks.iter().map(|block| block.seq).collect())
            .collect();
        assert_eq!(order, [vec![1, 4, 2], vec![5, 8, 9]]);
    }
}
