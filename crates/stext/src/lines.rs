//! Puts characters together into lines and adds the spaces that only show as gaps.

use std::ops::Range;

use rupdf_core::text::visual_order;
use rupdf_core::{CancelToken, Cancelled, Rect};

use crate::frame::{Extent, Frame, shared};
use crate::letters::{is_ideographic, is_rtl};
use crate::raw::{RawChar, RawLine};
use crate::tags::Tags;
use crate::{StextOptions, Style, Tuning, bidi};

/// Directions told apart on one page; further ones join the closest.
const MAX_DIRECTIONS: usize = 256;
/// Rows and lines that a run is compared with. Real pages need two or three.
const MAX_COMPARED: usize = 16;
/// Part of an em above and below the baseline where most of a letter is.
const BODY_ABOVE: f32 = 0.7;
const BODY_BELOW: f32 = 0.2;

/// How lines are built.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LineRules<'page> {
    pub(crate) options: &'page StextOptions,
    /// Keeps content of different structure elements apart when present.
    pub(crate) tags: Option<&'page Tags>,
}

/// Characters painted one after another along one baseline.
#[derive(Debug, Clone)]
struct Run {
    chars: Range<usize>,
    u0: f32,
    u1: f32,
    v: f32,
    size: f32,
    node: u32,
    is_blank: bool,
}

/// Characters that move together when the line is sorted.
#[derive(Debug, Clone)]
struct Cluster {
    chars: Range<usize>,
    u0: f32,
    u1: f32,
    size: f32,
    first: char,
}

impl Cluster {
    fn is_space(&self) -> bool {
        self.first.is_whitespace()
    }
}

/// Groups characters, given in painting order, into lines.
pub(crate) fn build(
    chars: &[RawChar],
    rules: LineRules<'_>,
    cancel: &CancelToken,
) -> Result<Vec<RawLine>, Cancelled> {
    let mut lines = Vec::new();
    for direction in split_directions(chars, rules) {
        cancel.check()?;
        for row in split_rows(direction.runs, direction.is_vertical, &rules.options.tuning) {
            cancel.check()?;
            for layer in split_layers(row, &rules.options.tuning) {
                add_lines(chars, &layer, &direction.frame, rules, &mut lines);
            }
        }
    }
    Ok(lines)
}

/// Runs of text that all advance in one direction.
struct Direction {
    frame: Frame,
    is_vertical: bool,
    runs: Vec<Run>,
}

fn split_directions(chars: &[RawChar], rules: LineRules<'_>) -> Vec<Direction> {
    let tuning = &rules.options.tuning;
    let mut directions: Vec<Direction> = Vec::new();
    let mut current = 0;
    let mut node = (0, 0);
    let mut start = 0;
    while start < chars.len() {
        let cluster = cluster_at(chars, start);
        let Some(first) = chars.get(start) else {
            break;
        };
        start = cluster.end;
        let fits = |known: &Direction| {
            known.is_vertical == first.is_vertical
                && known.frame.is_parallel(first.frame, tuning.direction_sine)
        };
        if !directions.get(current).is_some_and(fits) {
            current = match directions.iter().position(fits) {
                Some(index) => index,
                None if directions.len() < MAX_DIRECTIONS => {
                    directions.push(Direction {
                        frame: first.frame,
                        is_vertical: first.is_vertical,
                        runs: Vec::new(),
                    });
                    directions.len() - 1
                }
                None => closest(&directions, first),
            };
        }
        let Some(direction) = directions.get_mut(current) else {
            continue;
        };
        if node.0 != first.node {
            node = (
                first.node,
                rules.tags.map_or(0, |tags| tags.block_node(first.node)),
            );
        }
        let (u0, u1) = advance_of(chars, &cluster, direction.frame);
        let run = Run {
            u0,
            u1,
            v: direction.frame.v(first.pen),
            size: first.ch.size,
            node: node.1,
            is_blank: first.ch.c.is_whitespace(),
            chars: cluster,
        };
        match direction.runs.last_mut() {
            Some(last) if continues(chars, last, &run, direction.frame, tuning) => {
                last.chars.end = run.chars.end;
                if last.is_blank == run.is_blank {
                    (last.u0, last.u1) = (last.u0.min(run.u0), last.u1.max(run.u1));
                } else if last.is_blank {
                    // Spaces do not count for the extent of a run.
                    (last.u0, last.u1, last.is_blank) = (run.u0, run.u1, false);
                }
            }
            _ => direction.runs.push(run),
        }
    }
    directions
}

/// Returns the characters of the cluster that starts at `start`.
fn cluster_at(chars: &[RawChar], start: usize) -> Range<usize> {
    let more = chars
        .iter()
        .skip(start + 1)
        .take_while(|raw| !raw.starts)
        .count();
    start..start + 1 + more
}

/// Returns the smallest and largest `u` that the pen reaches in a cluster.
fn advance_of(chars: &[RawChar], cluster: &Range<usize>, frame: Frame) -> (f32, f32) {
    chars
        .get(cluster.clone())
        .unwrap_or_default()
        .iter()
        .flat_map(|raw| [frame.u(raw.pen), frame.u(raw.end)])
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(low, high), u| {
            (low.min(u), high.max(u))
        })
}

fn closest(directions: &[Direction], raw: &RawChar) -> usize {
    let likeness = |known: &Direction| {
        let (a, b) = (known.frame.along, raw.frame.along);
        let same_mode = known.is_vertical == raw.is_vertical;
        a.x * b.x + a.y * b.y - if same_mode { 0.0 } else { 4.0 }
    };
    directions
        .iter()
        .enumerate()
        .max_by(|a, b| likeness(a.1).total_cmp(&likeness(b.1)))
        .map_or(0, |(index, _)| index)
}

/// Returns `true` when `next`, a single cluster, continues the run painted before it.
fn continues(chars: &[RawChar], run: &Run, next: &Run, frame: Frame, tuning: &Tuning) -> bool {
    if run.node != next.node
        || (run.size - next.size).abs() > 0.05 * run.size
        || (run.v - next.v).abs() > tuning.run_baseline_shift * run.size
    {
        return false;
    }
    let Some(last) = chars.get(run.chars.end.saturating_sub(1)) else {
        return false;
    };
    let (u0, u1) = (
        frame.u(last.pen).min(frame.u(last.end)),
        frame.u(last.pen).max(frame.u(last.end)),
    );
    let limits = -0.5 * run.size..=tuning.run_gap * run.size;
    let first = chars.get(next.chars.start).map_or(' ', |raw| raw.ch.c);
    let goes_left = is_rtl(first) || is_rtl(last.ch.c);
    limits.contains(&(next.u0 - u1)) || (goes_left && limits.contains(&(u0 - next.u1)))
}

/// Runs whose heights overlap.
struct Row {
    v: f32,
    size: f32,
    runs: Vec<Run>,
}

fn split_rows(mut runs: Vec<Run>, is_vertical: bool, tuning: &Tuning) -> Vec<Vec<Run>> {
    let body = |v: f32, size: f32| {
        if is_vertical {
            (v - 0.5 * size, v + 0.5 * size)
        } else {
            (v - BODY_ABOVE * size, v + BODY_BELOW * size)
        }
    };
    runs.sort_by(|a, b| a.v.total_cmp(&b.v));
    let mut rows: Vec<Row> = Vec::new();
    for run in runs {
        let mut best: Option<(f32, usize)> = None;
        for (index, row) in rows.iter().enumerate().rev().take(MAX_COMPARED) {
            let smaller = row.size.min(run.size);
            if row.size.max(run.size) >= tuning.drop_cap_size * smaller {
                continue;
            }
            let height = (BODY_ABOVE + BODY_BELOW) * smaller;
            let share = shared(body(row.v, row.size), body(run.v, run.size)) / height;
            if share >= tuning.row_overlap && best.is_none_or(|(known, _)| share > known) {
                best = Some((share, index));
            }
        }
        match best.and_then(|(_, index)| rows.get_mut(index)) {
            Some(row) => {
                if run.size > row.size {
                    (row.v, row.size) = (run.v, run.size);
                }
                row.runs.push(run);
            }
            None => rows.push(Row {
                v: run.v,
                size: run.size,
                runs: vec![run],
            }),
        }
    }
    rows.into_iter().map(|row| row.runs).collect()
}

/// Splits a row where runs lie on top of each other, or far apart.
fn split_layers(mut row: Vec<Run>, tuning: &Tuning) -> Vec<Vec<Run>> {
    row.sort_by(|a, b| a.u0.total_cmp(&b.u0));
    let mut layers: Vec<Vec<Run>> = Vec::new();
    // End of each layer, not counting spaces.
    let mut ends: Vec<f32> = Vec::new();
    for run in row {
        let width = run.u1 - run.u0;
        let allowed = (tuning.run_overlap * width).max(0.3 * run.size);
        let mut best: Option<(f32, usize)> = None;
        for (index, layer) in layers.iter().enumerate().rev().take(MAX_COMPARED) {
            let (Some(last), Some(end)) = (layer.last(), ends.get(index)) else {
                continue;
            };
            let gap = run.u0 - end;
            let size = run.size.max(last.size);
            let fits = last.node == run.node
                && gap >= -allowed
                && gap <= tuning.line_gap_with_space * size;
            if fits && best.is_none_or(|(known, _)| gap.abs() < known) {
                best = Some((gap.abs(), index));
            }
        }
        match best {
            Some((_, index)) => {
                if let (Some(layer), Some(end)) = (layers.get_mut(index), ends.get_mut(index)) {
                    if !run.is_blank {
                        *end = end.max(run.u1);
                    }
                    layer.push(run);
                }
            }
            None => {
                ends.push(if run.is_blank { run.u0 } else { run.u1 });
                layers.push(vec![run]);
            }
        }
    }
    layers
}

/// Sorts the characters of a layer, splits it at wide gaps, and adds the lines.
fn add_lines(
    chars: &[RawChar],
    layer: &[Run],
    frame: &Frame,
    rules: LineRules<'_>,
    lines: &mut Vec<RawLine>,
) {
    let tuning = &rules.options.tuning;
    let mut clusters: Vec<Cluster> = Vec::new();
    for run in layer {
        let mut start = run.chars.start;
        while start < run.chars.end {
            let range = cluster_at(chars, start);
            start = range.end;
            let Some(first) = chars.get(range.start) else {
                break;
            };
            let (u0, u1) = advance_of(chars, &range, *frame);
            clusters.push(Cluster {
                chars: range,
                u0,
                u1,
                size: first.ch.size,
                first: first.ch.c,
            });
        }
    }
    clusters.sort_by(|a, b| a.u0.total_cmp(&b.u0));
    let node = layer.first().map_or(0, |run| run.node);
    let mut piece: Vec<Cluster> = Vec::new();
    let mut spaces: Vec<Cluster> = Vec::new();
    // End of the last cluster that is not a space.
    let mut end: Option<(f32, f32)> = None;
    let mut finish = |piece: &mut Vec<Cluster>| {
        lines.extend(make_line(chars, piece, *frame, node, rules));
        piece.clear();
    };
    for cluster in clusters {
        if cluster.is_space() {
            if end.is_some() {
                spaces.push(cluster);
            }
            continue;
        }
        if let Some((u1, size)) = end {
            let gap = cluster.u0 - u1;
            let limit = if spaces.is_empty() {
                tuning.line_gap
            } else {
                tuning.line_gap_with_space
            };
            if gap > limit * size.max(cluster.size) {
                finish(&mut piece);
                spaces.clear();
            } else if rules.options.preserve_whitespace {
                piece.append(&mut spaces);
            } else {
                let is_visible = gap >= tuning.spurious_space_gap * cluster.size;
                piece.extend(spaces.drain(..).next().filter(|_| is_visible));
            }
        }
        end = Some((
            end.filter(|_| !piece.is_empty())
                .map_or(cluster.u1, |(u1, _)| u1.max(cluster.u1)),
            cluster.size,
        ));
        piece.push(cluster);
    }
    finish(&mut piece);
}

/// Returns the letter spacing of a line, in em: the gap that most neighboring letters have.
fn tracking(clusters: &[Cluster], tuning: &Tuning) -> f32 {
    let mut gaps: Vec<f32> = clusters
        .windows(2)
        .filter_map(|pair| match pair {
            [a, b] if !a.is_space() && !b.is_space() => Some((b.u0 - a.u1) / a.size.min(b.size)),
            _ => None,
        })
        .collect();
    if gaps.len() < tuning.tracking_samples {
        return 0.0;
    }
    gaps.sort_by(f32::total_cmp);
    // The lower quartile, because the gaps between words are larger.
    gaps.get(gaps.len() / 4)
        .map_or(0.0, |gap| gap.clamp(0.0, tuning.max_tracking))
}

/// Makes a line of clusters sorted by position, or `None` if there are none.
fn make_line(
    chars: &[RawChar],
    clusters: &[Cluster],
    frame: Frame,
    node: u32,
    rules: LineRules<'_>,
) -> Option<RawLine> {
    let tuning = &rules.options.tuning;
    let first = chars.get(clusters.first()?.chars.start)?;
    let is_vertical = first.is_vertical;
    let spacing = tracking(clusters, tuning);
    // Characters of each cluster in visual order, with the added spaces.
    let mut visual: Vec<Vec<RawChar>> = Vec::with_capacity(clusters.len());
    let mut previous: Option<&Cluster> = None;
    for cluster in clusters {
        if let Some(before) = previous.filter(|_| !rules.options.inhibit_spaces)
            && is_gap(before, cluster, spacing, tuning)
        {
            visual.extend(
                chars
                    .get(before.chars.end - 1)
                    .map(|raw| vec![space_after(raw, before.u1, cluster.u0, frame)]),
            );
        }
        visual.push(chars.get(cluster.chars.clone())?.to_vec());
        previous = Some(cluster);
    }
    let mut is_line_rtl = false;
    if !is_vertical {
        is_line_rtl = put_in_reading_order(&mut visual);
    }
    let mut line = RawLine {
        frame,
        is_vertical,
        u0: clusters.iter().map(|c| c.u0).fold(f32::INFINITY, f32::min),
        u1: clusters
            .iter()
            .map(|c| c.u1)
            .fold(f32::NEG_INFINITY, f32::max),
        v: 0.0,
        size: 0.0,
        bbox: Rect::INVALID,
        is_rtl: is_line_rtl,
        node,
        seq: 0,
        chars: visual.into_iter().flatten().collect(),
    };
    measure(&mut line, tuning);
    Some(line)
}

/// Returns `true` when the gap between two clusters stands for a space.
fn is_gap(before: &Cluster, after: &Cluster, spacing: f32, tuning: &Tuning) -> bool {
    if before.is_space() || after.is_space() {
        return false;
    }
    let least = if is_ideographic(before.first) && is_ideographic(after.first) {
        tuning.ideograph_space_gap
    } else {
        tuning.space_gap
    };
    (after.u0 - before.u1) / before.size.min(after.size) > spacing + least
}

/// Makes a space that fills the gap after a character.
fn space_after(raw: &RawChar, u0: f32, u1: f32, frame: Frame) -> RawChar {
    let height = frame.extent(raw.ch.quad);
    let v = frame.v(raw.pen);
    let mut space = *raw;
    space.starts = true;
    space.pen = frame.point(u0, v);
    space.end = frame.point(u1, v);
    space.ch.c = ' ';
    space.ch.origin = space.pen;
    space.ch.quad = frame.quad(Extent { u0, u1, ..height }, raw.is_vertical);
    space.ch.style = raw.ch.style.without(Style::UNKNOWN | Style::CLIPPED) | Style::SYNTHETIC;
    space
}

/// Makes a space that fills the gap between a line and the line to its right.
pub(crate) fn space_between(left: &RawLine, right: &RawLine) -> Option<RawChar> {
    let raw = if left.is_rtl {
        left.chars.first()
    } else {
        left.chars.last()
    };
    raw.map(|raw| space_after(raw, left.u1, right.u0.max(left.u1), left.frame))
}

/// Sorts clusters from visual to reading order; returns `true` for a right-to-left line.
fn put_in_reading_order(visual: &mut Vec<Vec<RawChar>>) -> bool {
    let firsts: Vec<char> = visual
        .iter()
        .map(|cluster| cluster.first().map_or(' ', |raw| raw.ch.c))
        .collect();
    let given: Vec<u8> = visual
        .iter()
        .map(|cluster| cluster.first().map_or(0, |raw| raw.ch.bidi_level))
        .collect();
    let (levels, is_rtl) = if given.iter().any(|level| *level > 0) {
        // The document says how the text was laid out. Spaces added in between take the lower
        // level of their neighbors.
        let mut levels = given;
        for index in 1..levels.len().saturating_sub(1) {
            let is_added = visual
                .get(index)
                .and_then(|cluster| cluster.first())
                .is_some_and(|raw| raw.ch.style.contains(Style::SYNTHETIC));
            if is_added {
                levels[index] = levels[index - 1].min(levels[index + 1]);
            }
        }
        let is_rtl = levels.iter().min().is_some_and(|lowest| lowest % 2 == 1);
        (levels, is_rtl)
    } else {
        match bidi::levels(&firsts) {
            Some(found) => (found.levels, found.is_rtl),
            None => return false,
        }
    };
    // Reversing nested sequences twice restores them, so the reordering is its own inverse.
    let mut sorted = Vec::with_capacity(visual.len());
    for index in visual_order(&levels) {
        let Some(cluster) = visual.get_mut(index) else {
            continue;
        };
        for raw in cluster.iter_mut() {
            raw.ch.bidi_level = levels[index];
        }
        sorted.push(std::mem::take(cluster));
    }
    *visual = sorted;
    is_rtl
}

/// Makes a line of some characters of another one; `None` if only spaces are left.
pub(crate) fn part_of(line: &RawLine, chars: &[RawChar], tuning: &Tuning) -> Option<RawLine> {
    let is_ink = |raw: &RawChar| !raw.ch.c.is_whitespace();
    let first = chars.iter().position(is_ink)?;
    let last = chars.iter().rposition(is_ink)?;
    let chars = chars.get(first..=last)?.to_vec();
    let (u0, u1) = advance_of(&chars, &(0..chars.len()), line.frame);
    let mut part = RawLine {
        chars,
        u0,
        u1,
        ..line.clone()
    };
    measure(&mut part, tuning);
    Some(part)
}

/// Fills in the size, baseline, box, and order of a line, and marks superscripts and subscripts.
pub(crate) fn measure(line: &mut RawLine, tuning: &Tuning) {
    let mut sizes: Vec<f32> = line
        .chars
        .iter()
        .filter(|raw| !raw.ch.c.is_whitespace())
        .map(|raw| raw.ch.size)
        .collect();
    sizes.sort_by(f32::total_cmp);
    line.size = sizes.get(sizes.len() / 2).copied().unwrap_or_default();
    let frame = line.frame;
    let mut baselines: Vec<f32> = line
        .chars
        .iter()
        .filter(|raw| raw.ch.size >= 0.9 * line.size)
        .map(|raw| frame.v(raw.pen))
        .collect();
    baselines.sort_by(f32::total_cmp);
    line.v = baselines
        .get(baselines.len() / 2)
        .copied()
        .unwrap_or_default();
    line.seq = line.chars.iter().map(|raw| raw.seq).min().unwrap_or(0);
    line.bbox = line.chars.iter().fold(Rect::INVALID, |area, raw| {
        area.enclose(raw.ch.quad.bounds())
    });
    if line.is_vertical {
        return;
    }
    for raw in &mut line.chars {
        if raw.ch.size > tuning.script_size * line.size {
            continue;
        }
        let rise = (line.v - frame.v(raw.pen)) / line.size;
        if rise >= tuning.superscript_rise {
            raw.ch.style |= Style::SUPERSCRIPT;
        } else if -rise >= tuning.subscript_drop {
            raw.ch.style |= Style::SUBSCRIPT;
        }
    }
}

/// Returns the position of the top and bottom of most letters of a line.
pub(crate) fn body(line: &RawLine) -> (f32, f32) {
    (
        line.v - BODY_ABOVE * line.size,
        line.v + BODY_BELOW * line.size,
    )
}
