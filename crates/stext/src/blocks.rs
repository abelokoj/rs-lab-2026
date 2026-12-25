//! Puts lines together into blocks and paragraphs.

use crate::frame::{Frame, shared};
use crate::letters::list_marker;
use crate::lines::{body, measure, space_between};
use crate::raw::{RawBlock, RawLine};
use crate::{TextRole, Tuning};

/// Blocks that a line is compared with. Pages have a few columns.
const MAX_COMPARED: usize = 32;
/// Lines that must follow each other before their distance says what is usual on the page.
const LEADING_SAMPLES: usize = 5;
/// Letters that a drop cap may have, with a quotation mark.
const MAX_DROP_CAP: usize = 2;
/// Drop caps looked for on one page.
const MAX_DROP_CAPS: usize = 64;

/// A line in axes that it shares with the lines around it.
#[derive(Debug)]
struct Placed {
    line: RawLine,
    u0: f32,
    u1: f32,
    v: f32,
}

/// Lines that follow each other.
#[derive(Debug)]
struct Growing {
    lines: Vec<RawLine>,
    /// Extent of all lines, and of the last one.
    all: (f32, f32),
    last: (f32, f32),
    v: f32,
    size: f32,
    /// Distance between the baselines, once two lines are known.
    leading: Option<f32>,
}

/// Groups lines into blocks.
pub(crate) fn build(lines: Vec<RawLine>, tuning: &Tuning) -> Vec<RawBlock> {
    let mut blocks = Vec::new();
    for (frame, _, lines) in by_direction(join_drop_caps(lines, tuning), tuning) {
        let mut placed: Vec<Placed> = lines.into_iter().map(|line| place(line, frame)).collect();
        placed.sort_by(|a, b| a.v.total_cmp(&b.v).then(a.u0.total_cmp(&b.u0)));
        let limit = usual_leading(&placed, tuning) * tuning.leading_slack;
        let limit = limit.min(tuning.max_leading);
        blocks.extend(
            grow(placed, limit, tuning)
                .into_iter()
                .map(|block| RawBlock::text(block.lines, TextRole::Body)),
        );
    }
    blocks
}

/// Separates lines that do not run in the same direction, or are written the same way.
fn by_direction(lines: Vec<RawLine>, tuning: &Tuning) -> Vec<(Frame, bool, Vec<RawLine>)> {
    let mut groups: Vec<(Frame, bool, Vec<RawLine>)> = Vec::new();
    for line in lines {
        let known = groups.iter_mut().find(|(frame, is_vertical, _)| {
            *is_vertical == line.is_vertical
                && frame.is_parallel(line.frame, tuning.block_direction_sine)
        });
        match known {
            Some((_, _, group)) => group.push(line),
            None => groups.push((line.frame, line.is_vertical, vec![line])),
        }
    }
    groups
}

fn place(line: RawLine, frame: Frame) -> Placed {
    let start = line.frame.point(line.u0, line.v);
    let end = line.frame.point(line.u1, line.v);
    Placed {
        u0: frame.u(start).min(frame.u(end)),
        u1: frame.u(start).max(frame.u(end)),
        v: f32::midpoint(frame.v(start), frame.v(end)),
        line,
    }
}

/// Returns the distance between baselines, in em, that most lines have to the line below them.
fn usual_leading(placed: &[Placed], tuning: &Tuning) -> f32 {
    let mut distances: Vec<f32> = Vec::new();
    for (index, line) in placed.iter().enumerate() {
        let below = placed
            .iter()
            .skip(index + 1)
            .take(MAX_COMPARED)
            .find(|next| {
                next.v - line.v > 0.5 * line.line.size
                    && shared((line.u0, line.u1), (next.u0, next.u1)) > 0.0
            });
        if let Some(next) = below {
            let distance = (next.v - line.v) / line.line.size.max(next.line.size);
            if distance <= tuning.max_leading {
                distances.push(distance);
            }
        }
    }
    if distances.len() < LEADING_SAMPLES {
        return tuning.default_leading;
    }
    distances.sort_by(f32::total_cmp);
    distances
        .get(distances.len() / 2)
        .map_or(tuning.default_leading, |d| d.max(tuning.default_leading))
}

/// Appends each line to the block it continues.
fn grow(placed: Vec<Placed>, limit: f32, tuning: &Tuning) -> Vec<Growing> {
    let mut blocks: Vec<Growing> = Vec::new();
    for next in placed {
        let size = next.line.size;
        let mut best: Option<(f32, usize)> = None;
        let mut same_row = None;
        for (index, block) in blocks.iter().enumerate().rev().take(MAX_COMPARED) {
            if block.lines.last().map(|line| line.node) != Some(next.line.node) {
                continue;
            }
            let ratio = block.size.max(size) / block.size.min(size);
            if ratio > tuning.block_size_ratio {
                continue;
            }
            let distance = (next.v - block.v) / block.size.max(size);
            if distance < 0.5 {
                if is_rest_of_row(block, &next, tuning) {
                    same_row = Some(index);
                    break;
                }
                continue;
            }
            let is_near = distance <= limit
                && block
                    .leading
                    .is_none_or(|leading| next.v - block.v <= leading * tuning.leading_slack);
            let width = (block.last.1 - block.last.0).min(next.u1 - next.u0);
            let overlap = shared(block.last, (next.u0, next.u1));
            if is_near
                && overlap >= tuning.block_overlap * width
                && best.is_none_or(|(known, _)| distance < known)
            {
                best = Some((distance, index));
            }
        }
        if let Some(block) = same_row.and_then(|index| blocks.get_mut(index)) {
            block.append(next, tuning);
        } else if let Some(block) = best.and_then(|(_, index)| blocks.get_mut(index)) {
            block.push(next);
        } else {
            blocks.push(Growing {
                all: (next.u0, next.u1),
                last: (next.u0, next.u1),
                v: next.v,
                size,
                leading: None,
                lines: vec![next.line],
            });
        }
    }
    blocks
}

/// Returns `true` when a line was split at a wide word space and `next` is what follows it.
fn is_rest_of_row(block: &Growing, next: &Placed, tuning: &Tuning) -> bool {
    let gap = next.u0 - block.last.1;
    block.lines.len() >= 2
        && gap >= 0.0
        && gap <= tuning.same_row_gap * block.size
        && next.u1 <= block.all.1 + tuning.column_gap * block.size
}

impl Growing {
    fn push(&mut self, next: Placed) {
        let distance = next.v - self.v;
        self.leading = Some(self.leading.map_or(distance, |known| known.min(distance)));
        self.all = (self.all.0.min(next.u0), self.all.1.max(next.u1));
        self.last = (next.u0, next.u1);
        self.v = next.v;
        self.size = next.line.size;
        self.lines.push(next.line);
    }

    /// Adds the rest of the last line to it.
    fn append(&mut self, next: Placed, tuning: &Tuning) {
        self.last.1 = next.u1;
        self.all.1 = self.all.1.max(next.u1);
        let Some(line) = self.lines.last_mut() else {
            return;
        };
        join_lines(line, next.line, tuning);
    }
}

/// Appends the line to the right of `line` to it, with a space between them.
fn join_lines(line: &mut RawLine, right: RawLine, tuning: &Tuning) {
    let is_rtl = line.is_rtl;
    let space = space_between(line, &right);
    line.u1 = line.u1.max(right.u1);
    if is_rtl {
        let left = std::mem::replace(&mut line.chars, right.chars);
        line.chars.extend(space);
        line.chars.extend(left);
    } else {
        line.chars.extend(space);
        line.chars.extend(right.chars);
    }
    measure(line, tuning);
}

/// Puts each large initial in front of the line it starts.
fn join_drop_caps(mut lines: Vec<RawLine>, tuning: &Tuning) -> Vec<RawLine> {
    let is_cap = |line: &RawLine| {
        line.chars.len() <= MAX_DROP_CAP
            && !line.is_vertical
            && line.letters().any(char::is_alphanumeric)
    };
    let caps: Vec<usize> = (0..lines.len())
        .filter(|&index| lines.get(index).is_some_and(is_cap))
        .take(MAX_DROP_CAPS)
        .collect();
    let mut joined: Vec<usize> = Vec::new();
    for cap_index in caps {
        let Some(cap) = lines.get(cap_index) else {
            continue;
        };
        let cap_top = body(cap).0;
        let starts_here = |line: &RawLine| {
            let top = body(line).0;
            let gap = line.u0 - cap.u1;
            !line.is_vertical
                && line.node == cap.node
                && cap.size >= tuning.drop_cap_size * line.size
                && line.frame.is_parallel(cap.frame, tuning.direction_sine)
                && (top - cap_top).abs() <= 0.8 * line.size
                && cap.v >= line.v + 0.7 * line.size
                // The box of a letter may be a little wider than its ink.
                && gap >= -0.3 * line.size
                && gap <= tuning.drop_cap_gap * line.size
        };
        let Some(target) = lines.iter().position(starts_here) else {
            continue;
        };
        let cap_chars = cap.chars.clone();
        if let Some(line) = lines.get_mut(target) {
            line.chars.splice(0..0, cap_chars);
            line.seq = line
                .seq
                .min(line.chars.first().map_or(line.seq, |raw| raw.seq));
            // The line keeps its own extent and size; only its box grows.
            line.bbox = line
                .chars
                .iter()
                .fold(line.bbox, |area, raw| area.enclose(raw.ch.quad.bounds()));
            joined.push(cap_index);
        }
    }
    let mut index = 0;
    lines.retain(|_| {
        index += 1;
        !joined.contains(&(index - 1))
    });
    lines
}

/// Splits blocks where a paragraph or list item starts.
pub(crate) fn split_paragraphs(blocks: Vec<RawBlock>, tuning: &Tuning) -> Vec<RawBlock> {
    let mut paragraphs = Vec::with_capacity(blocks.len());
    for mut block in blocks {
        let Some(text) = block.as_text_mut() else {
            paragraphs.push(block);
            continue;
        };
        let role = text.role;
        let lines = std::mem::take(&mut text.lines);
        let starts = paragraph_starts(&lines, tuning);
        let mut current: Vec<RawLine> = Vec::new();
        for (line, starts_here) in lines.into_iter().zip(starts) {
            if starts_here && !current.is_empty() {
                paragraphs.push(RawBlock::text(std::mem::take(&mut current), role));
            }
            current.push(line);
        }
        if !current.is_empty() {
            paragraphs.push(RawBlock::text(current, role));
        }
    }
    paragraphs
}

/// Tells for each line of a block whether it starts a paragraph.
fn paragraph_starts(lines: &[RawLine], tuning: &Tuning) -> Vec<bool> {
    // Distance from the side where lines start and from the side where they end.
    let low = lines
        .iter()
        .map(|line| line.u0)
        .fold(f32::INFINITY, f32::min);
    let high = lines
        .iter()
        .map(|line| line.u1)
        .fold(f32::NEG_INFINITY, f32::max);
    let margins = |line: &RawLine| {
        let (left, right) = (line.u0 - low, high - line.u1);
        if line.is_rtl {
            (right, left)
        } else {
            (left, right)
        }
    };
    let mut starts = Vec::with_capacity(lines.len());
    let mut previous: Option<&RawLine> = None;
    for line in lines {
        starts.push(previous.is_none_or(|before| {
            let (indent, _) = margins(line);
            let (indent_before, free_before) = margins(before);
            let is_indented = indent - indent_before > tuning.paragraph_indent * line.size
                && indent_before <= tuning.paragraph_indent * line.size
                && list_marker(before.letters()).is_none();
            let is_after_short_line = free_before > tuning.paragraph_short_line * (high - low)
                && before.letters().next_back().is_some_and(ends_sentence);
            is_indented
                || is_after_short_line
                || list_marker(line.letters()).is_some()
                || line.is_bold() != before.is_bold()
        }));
        previous = Some(line);
    }
    starts
}

/// Characters that a paragraph can end with.
fn ends_sentence(c: char) -> bool {
    matches!(
        c,
        '.' | '!'
            | '?'
            | ':'
            | ';'
            | '"'
            | '\u{201D}'
            | ')'
            | '\u{3002}'
            | '\u{FF01}'
            | '\u{FF1F}'
            | '\u{61F}'
            | '\u{6D4}'
    )
}
