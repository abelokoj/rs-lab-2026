//! Finds tables, with or without drawn lines.

use std::collections::BTreeMap;

use rupdf_core::{CancelToken, Cancelled, Point, Quad, Rect};

use crate::cover::{Cover, Span};
use crate::frame::{Frame, shared, touches};
use crate::lines::{measure, part_of};
use crate::raw::{RawBlock, RawCell, RawChar, RawContent, RawLine, RawTable, Rule};
use crate::tags::{TaggedCellPath, Tags};
use crate::{StextOptions, Style, TableKind, Tuning};

/// Ruled tables looked for on one page.
const MAX_TABLES: usize = 256;
/// Aligned lines from which a row is split although all its cells have borders.
const SPLIT_BORDERED: usize = 3;
/// Aligned lines from which a row is split when some borders are missing.
const SPLIT_OPEN: usize = 2;
/// Share of its column that a line of prose fills.
const FULL_LINE: f32 = 0.85;
/// Share of the lines of a prose column that are full.
const FULL_LINES: f32 = 0.5;
/// Share of the rows of a table without lines that have text in several columns.
const COMPLETE_ROWS: f32 = 0.5;
/// Share of a table's width that the lines above and below it must cover.
const RULE_COVER: f32 = 0.8;
/// Greatest distance in em between a table without inner lines and the lines around it.
const RULE_DISTANCE: f32 = 2.0;

/// The tables of a page, and the lines that belong to none.
pub(crate) struct Found {
    pub(crate) tables: Vec<RawBlock>,
    pub(crate) rest: Vec<RawLine>,
}

/// Finds the tables among the lines of a page, including structure-tagged and rotated tables.
pub(crate) fn find(
    mut lines: Vec<RawLine>,
    rules: &[Rule],
    tags: Option<&Tags>,
    options: &StextOptions,
    cancel: &CancelToken,
) -> Result<Found, Cancelled> {
    let tuning = &options.tuning;
    let mut tables = Vec::new();

    if let Some(tags) = tags
        && tags.has_tables()
    {
        let (tagged_tables, untagged_lines) =
            extract_tagged_tables(lines, rules, tags, tuning, cancel)?;
        tables.extend(tagged_tables);
        lines = untagged_lines;
    }

    let (level, non_level): (Vec<RawLine>, Vec<RawLine>) =
        lines.into_iter().partition(RawLine::is_level);
    let (level_tables, mut rest) = detect_level_tables(level, rules, options, cancel)?;
    tables.extend(level_tables);

    // Separate vertical writing-mode lines from sideways/rotated horizontal-mode text lines.
    let (vertical, rotated): (Vec<RawLine>, Vec<RawLine>) =
        non_level.into_iter().partition(|line| line.is_vertical);
    rest.extend(vertical);

    for (frame, cluster) in cluster_rotated_lines(rotated, tuning) {
        cancel.check()?;
        if cluster.len() < 2 {
            rest.extend(cluster);
            continue;
        }
        let projected_lines: Vec<RawLine> = cluster
            .into_iter()
            .map(|line| project_line(line, frame, tuning))
            .collect();
        let projected_rules = project_rules(rules, frame, tuning);
        let (found_rot, leftover_rot) =
            detect_level_tables(projected_lines, &projected_rules, options, cancel)?;
        tables.extend(
            found_rot
                .into_iter()
                .map(|block| unproject_table_block(block, frame)),
        );
        rest.extend(
            leftover_rot
                .into_iter()
                .map(|line| unproject_line(line, frame)),
        );
    }

    Ok(Found { tables, rest })
}

fn detect_level_tables(
    mut level: Vec<RawLine>,
    rules: &[Rule],
    options: &StextOptions,
    cancel: &CancelToken,
) -> Result<(Vec<RawBlock>, Vec<RawLine>), Cancelled> {
    let tuning = &options.tuning;
    let across = merge_rules(rules.iter().filter(|rule| rule.is_horizontal), tuning);
    let down = merge_rules(rules.iter().filter(|rule| !rule.is_horizontal), tuning);
    let mut tables = Vec::new();
    for lattice in lattices(&across, &down, tuning) {
        cancel.check()?;
        let (found, others) = read_lattice(&lattice, level, options);
        tables.extend(found);
        level = others;
    }
    cancel.check()?;
    let (found, others) = find_aligned(level, &across, tuning, cancel)?;
    tables.extend(found);
    Ok((tables, others))
}

fn cluster_rotated_lines(lines: Vec<RawLine>, tuning: &Tuning) -> Vec<(Frame, Vec<RawLine>)> {
    let mut clusters: Vec<(Frame, Vec<RawLine>)> = Vec::new();
    for line in lines {
        if let Some((_, group)) = clusters
            .iter_mut()
            .find(|(frame, _)| frame.is_parallel(line.frame, tuning.direction_sine))
        {
            group.push(line);
        } else {
            clusters.push((line.frame, vec![line]));
        }
    }
    clusters
}

fn project_point(point: Point, frame: Frame) -> Point {
    Point::new(frame.u(point), frame.v(point))
}

fn unproject_point(point: Point, frame: Frame) -> Point {
    frame.point(point.x, point.y)
}

fn project_quad(quad: Quad, frame: Frame) -> Quad {
    Quad {
        ul: project_point(quad.ul, frame),
        ur: project_point(quad.ur, frame),
        ll: project_point(quad.ll, frame),
        lr: project_point(quad.lr, frame),
    }
}

fn unproject_quad(quad: Quad, frame: Frame) -> Quad {
    Quad {
        ul: unproject_point(quad.ul, frame),
        ur: unproject_point(quad.ur, frame),
        ll: unproject_point(quad.ll, frame),
        lr: unproject_point(quad.lr, frame),
    }
}

fn unproject_rect(rect: Rect, frame: Frame) -> Rect {
    if !rect.is_valid() {
        return rect;
    }
    let corners = [
        frame.point(rect.x0, rect.y0),
        frame.point(rect.x1, rect.y0),
        frame.point(rect.x0, rect.y1),
        frame.point(rect.x1, rect.y1),
    ];
    corners.into_iter().fold(Rect::INVALID, |acc, p| {
        acc.enclose(Rect::new(p.x, p.y, p.x, p.y))
    })
}

fn project_line(mut line: RawLine, frame: Frame, tuning: &Tuning) -> RawLine {
    for raw in &mut line.chars {
        raw.pen = project_point(raw.pen, frame);
        raw.end = project_point(raw.end, frame);
        raw.frame = Frame::HORIZONTAL;
        raw.ch.origin = project_point(raw.ch.origin, frame);
        raw.ch.quad = project_quad(raw.ch.quad, frame);
    }
    line.frame = Frame::HORIZONTAL;
    let mut u_min = f32::INFINITY;
    let mut u_max = f32::NEG_INFINITY;
    for raw in &line.chars {
        u_min = u_min.min(raw.pen.x).min(raw.end.x);
        u_max = u_max.max(raw.pen.x).max(raw.end.x);
    }
    if u_min.is_finite() && u_max.is_finite() {
        line.u0 = u_min;
        line.u1 = u_max;
    }
    measure(&mut line, tuning);
    line
}

fn unproject_line(mut line: RawLine, frame: Frame) -> RawLine {
    for raw in &mut line.chars {
        raw.pen = unproject_point(raw.pen, frame);
        raw.end = unproject_point(raw.end, frame);
        raw.frame = frame;
        raw.ch.origin = unproject_point(raw.ch.origin, frame);
        raw.ch.quad = unproject_quad(raw.ch.quad, frame);
    }
    line.frame = frame;
    line.bbox = line.chars.iter().fold(Rect::INVALID, |area, raw| {
        area.enclose(raw.ch.quad.bounds())
    });
    line
}

fn unproject_table_block(mut block: RawBlock, frame: Frame) -> RawBlock {
    block.bbox = unproject_rect(block.bbox, frame);
    if let RawContent::Table(table) = &mut block.content {
        let mut union = Rect::INVALID;
        for cell in &mut table.cells {
            cell.bbox = unproject_rect(cell.bbox, frame);
            union = union.enclose(cell.bbox);
            cell.lines = std::mem::take(&mut cell.lines)
                .into_iter()
                .map(|line| unproject_line(line, frame))
                .collect();
        }
        if union.is_valid() {
            block.bbox = union;
        }
    }
    block
}

fn project_rules(rules: &[Rule], frame: Frame, tuning: &Tuning) -> Vec<Rule> {
    let mut out = Vec::with_capacity(rules.len());
    for rule in rules {
        let (p0, p1) = if rule.is_horizontal {
            (Point::new(rule.from, rule.at), Point::new(rule.to, rule.at))
        } else {
            (Point::new(rule.at, rule.from), Point::new(rule.at, rule.to))
        };
        let q0 = project_point(p0, frame);
        let q1 = project_point(p1, frame);
        if (q0.y - q1.y).abs() <= tuning.rule_snap {
            out.push(Rule {
                is_horizontal: true,
                at: f32::midpoint(q0.y, q1.y),
                from: q0.x.min(q1.x),
                to: q0.x.max(q1.x),
                thickness: rule.thickness,
            });
        } else if (q0.x - q1.x).abs() <= tuning.rule_snap {
            out.push(Rule {
                is_horizontal: false,
                at: f32::midpoint(q0.x, q1.x),
                from: q0.y.min(q1.y),
                to: q0.y.max(q1.y),
                thickness: rule.thickness,
            });
        }
    }
    out
}

#[derive(Default)]
struct TaggedCellDraft {
    is_header: bool,
    row_span_hint: Option<usize>,
    col_span_hint: Option<usize>,
    lines: Vec<RawLine>,
}

type TaggedCellEntry = (TaggedCellPath, RawLine);
type OrderedTaggedTable = (u32, u32, Vec<TaggedCellEntry>);

fn extract_tagged_tables(
    lines: Vec<RawLine>,
    rules: &[Rule],
    tags: &Tags,
    tuning: &Tuning,
    cancel: &CancelToken,
) -> Result<(Vec<RawBlock>, Vec<RawLine>), Cancelled> {
    let mut by_table: BTreeMap<u32, Vec<TaggedCellEntry>> = BTreeMap::new();
    let mut untagged = Vec::new();

    for line in lines {
        let raw_node = line.chars.first().map_or(line.node, |ch| ch.node);
        if let Some(path) = tags.table_cell_path(raw_node) {
            by_table
                .entry(path.table_node)
                .or_default()
                .push((path, line));
        } else {
            untagged.push(line);
        }
    }

    if by_table.is_empty() {
        return Ok((Vec::new(), untagged));
    }

    let mut ordered_tables: Vec<OrderedTaggedTable> = by_table
        .into_iter()
        .map(|(table_node, items)| (tags.rank(table_node), table_node, items))
        .collect();
    ordered_tables.sort_by_key(|(rank, node, _)| (*rank, *node));

    let mut tables = Vec::new();
    for (_, table_node, items) in ordered_tables {
        cancel.check()?;
        match build_one_tagged_table(table_node, items, rules, tags, tuning) {
            Ok(block) => tables.push(block),
            Err(rejected_lines) => untagged.extend(rejected_lines),
        }
    }

    Ok((tables, untagged))
}

fn build_one_tagged_table(
    table_node: u32,
    items: Vec<TaggedCellEntry>,
    rules: &[Rule],
    tags: &Tags,
    tuning: &Tuning,
) -> Result<RawBlock, Vec<RawLine>> {
    let Some(first_line) = items.first().map(|(_, line)| line) else {
        return Err(Vec::new());
    };
    let is_rotated = !first_line.is_vertical && !first_line.is_level();
    let frame = if is_rotated {
        first_line.frame
    } else {
        Frame::HORIZONTAL
    };

    // Group lines into logical rows (by `TR` structure node when present, otherwise by baseline `v`).
    let has_tr = items.iter().any(|(path, _)| path.row_node.is_some());
    let mut row_groups: Vec<Vec<TaggedCellEntry>> = Vec::new();
    if has_tr {
        let mut tr_map: BTreeMap<(u32, u32), Vec<TaggedCellEntry>> = BTreeMap::new();
        for (path, mut line) in items {
            if is_rotated {
                line = project_line(line, frame, tuning);
            }
            let row_id = path.row_node.unwrap_or(path.cell_node);
            tr_map
                .entry((tags.rank(row_id), row_id))
                .or_default()
                .push((path, line));
        }
        row_groups.extend(tr_map.into_values());
    } else {
        let mut projected: Vec<TaggedCellEntry> = items
            .into_iter()
            .map(|(path, line)| {
                let line = if is_rotated {
                    project_line(line, frame, tuning)
                } else {
                    line
                };
                (path, line)
            })
            .collect();
        projected.sort_by(|a, b| a.1.v.total_cmp(&b.1.v));
        for (path, line) in projected {
            match row_groups
                .last_mut()
                .and_then(|g| g.last().map(|last| (last.1.v, last.1.size)).zip(Some(g)))
            {
                Some(((last_v, last_sz), group))
                    if (line.v - last_v).abs() <= 0.5 * last_sz.min(line.size) =>
                {
                    group.push((path, line));
                }
                _ => row_groups.push(vec![(path, line)]),
            }
        }
    }

    // Group lines within each row into distinct `TH`/`TD` cells in logical tag rank order.
    let mut draft_rows: Vec<Vec<TaggedCellDraft>> = Vec::with_capacity(row_groups.len());
    for row_items in row_groups {
        let mut cell_map: BTreeMap<(u32, u32), TaggedCellDraft> = BTreeMap::new();
        for (path, line) in row_items {
            let entry = cell_map
                .entry((tags.rank(path.cell_node), path.cell_node))
                .or_default();
            entry.is_header |= path.is_header;
            entry.row_span_hint = entry.row_span_hint.or(path.row_span_hint);
            entry.col_span_hint = entry.col_span_hint.or(path.col_span_hint);
            entry.lines.push(line);
        }
        let cells_in_row: Vec<TaggedCellDraft> = cell_map
            .into_values()
            .filter(|draft| !draft.lines.is_empty())
            .collect();
        if !cells_in_row.is_empty() {
            draft_rows.push(cells_in_row);
        }
    }

    let num_rows = draft_rows.len();
    let max_logical_cols = draft_rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|c| c.col_span_hint.unwrap_or(1))
                .sum::<usize>()
        })
        .max()
        .unwrap_or(0);

    if num_rows == 0 || max_logical_cols == 0 || (num_rows < 2 && max_logical_cols < 2) {
        let restore: Vec<RawLine> = draft_rows
            .into_iter()
            .flat_map(|r| r.into_iter().flat_map(|c| c.lines))
            .map(|line| {
                if is_rotated {
                    unproject_line(line, frame)
                } else {
                    line
                }
            })
            .collect();
        return Err(restore);
    }

    // Build reference horizontal column spans from rows that have the full cell count (if any) so
    // rows with fewer cells align or span across geometric columns accurately.
    let mut ref_cover = Cover::default();
    for row in &draft_rows {
        if row.len() == max_logical_cols && row.iter().all(|c| c.col_span_hint.unwrap_or(1) == 1) {
            for cell in row {
                let (x0, x1) = cell_x_range(&cell.lines);
                let sz = cell.lines.first().map_or(10.0, |l| l.size);
                ref_cover.add(Span::new(x0, x1), tuning.column_gap * 0.25 * sz);
            }
        }
    }
    let ref_spans = ref_cover.spans();
    let use_geom_spans = ref_spans.len() == max_logical_cols;
    let num_cols = max_logical_cols;

    let mut occupied = vec![vec![false; num_cols]; num_rows];
    let mut raw_cells = Vec::new();
    let mut row_y_ranges = vec![(f32::INFINITY, f32::NEG_INFINITY); num_rows];
    let mut col_x_ranges = vec![(f32::INFINITY, f32::NEG_INFINITY); num_cols];
    let mut row_all_headers = vec![true; num_rows];

    for (r_idx, row) in draft_rows.into_iter().enumerate() {
        let row_len = row.len();
        let mut cursor_col = 0_usize;
        for (c_pos, draft) in row.into_iter().enumerate() {
            while cursor_col < num_cols && occupied[r_idx][cursor_col] {
                cursor_col += 1;
            }
            let (cx0, cx1) = cell_x_range(&draft.lines);
            let (cy0, cy1) = cell_y_range(&draft.lines);
            row_y_ranges[r_idx].0 = row_y_ranges[r_idx].0.min(cy0);
            row_y_ranges[r_idx].1 = row_y_ranges[r_idx].1.max(cy1);
            row_all_headers[r_idx] &= draft.is_header;

            let (col_start, col_span) = if let Some(explicit_cs) = draft.col_span_hint {
                let start = cursor_col.min(num_cols - 1);
                let span = explicit_cs.min(num_cols - start).max(1);
                (start, span)
            } else if use_geom_spans && row_len < num_cols {
                let first_match = ref_spans
                    .iter()
                    .enumerate()
                    .skip(cursor_col)
                    .find(|(_, sp)| shared((sp.start, sp.end), (cx0, cx1)) > 0.0)
                    .map(|(idx, _)| idx)
                    .unwrap_or_else(|| cursor_col.min(num_cols - 1));
                let last_match = ref_spans
                    .iter()
                    .enumerate()
                    .skip(first_match)
                    .rfind(|(_, sp)| shared((sp.start, sp.end), (cx0, cx1)) > 0.0)
                    .map(|(idx, _)| idx)
                    .unwrap_or(first_match);
                let free_end = (first_match..=last_match)
                    .take_while(|&c| !occupied[r_idx][c])
                    .last()
                    .unwrap_or(first_match);
                // If this is the sole cell in a header/title row and spans beyond one column, or
                // overlaps multiple reference columns, honor its geometric span.
                let span = if row_len == 1
                    && c_pos == 0
                    && free_end == first_match
                    && cx1 > ref_spans[first_match].end
                {
                    num_cols - first_match
                } else {
                    (free_end + 1 - first_match).max(1)
                };
                (first_match, span)
            } else {
                let start = cursor_col.min(num_cols - 1);
                (start, 1)
            };

            let row_span = draft
                .row_span_hint
                .map_or(1, |rs| rs.min(num_rows - r_idx).max(1));

            for row_occ in occupied
                .iter_mut()
                .take((r_idx + row_span).min(num_rows))
                .skip(r_idx)
            {
                for cell_occ in row_occ
                    .iter_mut()
                    .take((col_start + col_span).min(num_cols))
                    .skip(col_start)
                {
                    *cell_occ = true;
                }
            }
            if col_span == 1 {
                col_x_ranges[col_start].0 = col_x_ranges[col_start].0.min(cx0);
                col_x_ranges[col_start].1 = col_x_ranges[col_start].1.max(cx1);
            }
            cursor_col = (col_start + col_span).min(num_cols);

            raw_cells.push(RawCell {
                row: r_idx,
                column: col_start,
                row_span,
                column_span: col_span,
                bbox: Rect::new(cx0, cy0, cx1, cy1),
                lines: draft.lines,
            });
        }
    }

    // Fill any single-column ranges that only had multi-column cells using uniform interpolation.
    let all_x0 = raw_cells
        .iter()
        .map(|c| c.bbox.x0)
        .fold(f32::INFINITY, f32::min);
    let all_x1 = raw_cells
        .iter()
        .map(|c| c.bbox.x1)
        .fold(f32::NEG_INFINITY, f32::max);
    let step_x = ((all_x1 - all_x0).max(1.0)) / num_cols as f32;
    for (idx, range) in col_x_ranges.iter_mut().enumerate() {
        if !range.0.is_finite() || !range.1.is_finite() {
            let start = if use_geom_spans {
                ref_spans[idx].start
            } else {
                all_x0 + idx as f32 * step_x
            };
            let end = if use_geom_spans {
                ref_spans[idx].end
            } else {
                all_x0 + (idx + 1) as f32 * step_x
            };
            *range = (start, end);
        }
    }

    let column_edges = monotonic_edges(&col_x_ranges);
    let row_edges = monotonic_edges(&row_y_ranges);

    for cell in &mut raw_cells {
        let x0 = column_edges
            .get(cell.column)
            .copied()
            .unwrap_or(cell.bbox.x0);
        let x1 = column_edges
            .get(cell.column + cell.column_span)
            .copied()
            .unwrap_or(cell.bbox.x1);
        let y0 = row_edges.get(cell.row).copied().unwrap_or(cell.bbox.y0);
        let y1 = row_edges
            .get(cell.row + cell.row_span)
            .copied()
            .unwrap_or(cell.bbox.y1);
        cell.bbox = Rect::new(x0, y0, x1, y1);
    }
    raw_cells.sort_by_key(|cell| (cell.row, cell.column));

    let tagged_headers = row_all_headers.iter().take_while(|&&is_hdr| is_hdr).count();
    let table_area = Rect::new(
        column_edges.first().copied().unwrap_or(0.0),
        row_edges.first().copied().unwrap_or(0.0),
        column_edges.last().copied().unwrap_or(0.0),
        row_edges.last().copied().unwrap_or(0.0),
    );
    let effective_rules = if is_rotated {
        project_rules(rules, frame, tuning)
    } else {
        rules.to_vec()
    };
    let touching_rules = effective_rules
        .iter()
        .filter(|r| {
            let r_box = if r.is_horizontal {
                Rect::new(r.from, r.at, r.to, r.at)
            } else {
                Rect::new(r.at, r.from, r.at, r.to)
            };
            touches(
                r_box,
                table_area.inset(-tuning.rule_snap, -tuning.rule_snap),
            )
        })
        .count();
    let kind = if touching_rules >= num_rows + num_cols {
        TableKind::Ruled
    } else if touching_rules > 0 {
        TableKind::PartlyRuled
    } else {
        TableKind::Unruled
    };

    let mut table = RawTable {
        kind,
        column_edges,
        row_edges,
        header_rows: 0,
        cells: raw_cells,
    };
    table.header_rows = if tagged_headers > 0 && tagged_headers < num_rows {
        tagged_headers
    } else {
        heavy_rows(&table)
    };

    let mut block = finish(table);
    block.node = table_node;
    if is_rotated {
        block = unproject_table_block(block, frame);
    }
    Ok(block)
}

fn cell_x_range(lines: &[RawLine]) -> (f32, f32) {
    lines
        .iter()
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), line| {
            (lo.min(line.bbox.x0), hi.max(line.bbox.x1))
        })
}

fn cell_y_range(lines: &[RawLine]) -> (f32, f32) {
    lines
        .iter()
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), line| {
            (lo.min(line.bbox.y0), hi.max(line.bbox.y1))
        })
}

fn monotonic_edges(ranges: &[(f32, f32)]) -> Vec<f32> {
    let mut edges = Vec::with_capacity(ranges.len() + 1);
    let Some(&(first_lo, _)) = ranges.first() else {
        return edges;
    };
    edges.push(first_lo);
    for pair in ranges.windows(2) {
        let [a, b] = pair else { continue };
        let prev = edges.last().copied().unwrap_or(a.0);
        edges.push(f32::midpoint(a.1, b.0).max(prev));
    }
    if let Some(&(_, last_hi)) = ranges.last() {
        let prev = edges.last().copied().unwrap_or(last_hi);
        edges.push(last_hi.max(prev));
    }
    edges
}

/// A drawn line, with its broken pieces joined.
#[derive(Debug, Clone, Copy)]
struct Stroke {
    at: f32,
    from: f32,
    to: f32,
}

/// Joins pieces of lines at one position. All rules must have the same direction.
fn merge_rules<'a>(rules: impl Iterator<Item = &'a Rule>, tuning: &Tuning) -> Vec<Stroke> {
    let mut rules: Vec<&Rule> = rules.collect();
    rules.sort_by(|a, b| a.at.total_cmp(&b.at));
    let mut strokes: Vec<Stroke> = Vec::new();
    let mut remaining = rules.as_slice();
    while let Some(first) = remaining.first() {
        let limit = first.at + tuning.rule_snap;
        let count = remaining.partition_point(|rule| rule.at <= limit).max(1);
        let (near, after) = remaining.split_at(count);
        remaining = after;
        let mut group = near.to_vec();
        group.sort_by(|a, b| a.from.total_cmp(&b.from));
        let start = strokes.len();
        for rule in group {
            match strokes.get_mut(start..).and_then(<[Stroke]>::last_mut) {
                Some(last) if rule.from <= last.to + tuning.rule_join => {
                    last.to = last.to.max(rule.to);
                }
                _ => strokes.push(Stroke {
                    at: rule.at,
                    from: rule.from,
                    to: rule.to,
                }),
            }
        }
    }
    strokes.retain(|stroke| stroke.to - stroke.from >= tuning.min_rule_length);
    strokes.truncate(tuning.max_table_rules / 2);
    strokes
}

/// Lines across and down that touch each other.
#[derive(Debug, Default)]
struct Lattice {
    across: Vec<Stroke>,
    down: Vec<Stroke>,
}

fn lattices(across: &[Stroke], down: &[Stroke], tuning: &Tuning) -> Vec<Lattice> {
    let mut groups = Groups::new(across.len() + down.len());
    let snap = tuning.rule_snap;
    let reaches = |stroke: &Stroke, at: f32| (stroke.from - snap..=stroke.to + snap).contains(&at);
    for (row, a) in across.iter().enumerate() {
        for (column, d) in down.iter().enumerate() {
            if reaches(a, d.at) && reaches(d, a.at) {
                groups.join(row, across.len() + column);
            }
        }
    }
    let mut found: BTreeMap<usize, Lattice> = BTreeMap::new();
    for (index, stroke) in across.iter().enumerate() {
        let group = groups.root(index);
        found.entry(group).or_default().across.push(*stroke);
    }
    for (index, stroke) in down.iter().enumerate() {
        let group = groups.root(across.len() + index);
        found.entry(group).or_default().down.push(*stroke);
    }
    found
        .into_values()
        .filter(|lattice| !lattice.across.is_empty() && !lattice.down.is_empty())
        .take(MAX_TABLES)
        .collect()
}

/// Disjoint sets of numbers.
struct Groups(Vec<usize>);

impl Groups {
    fn new(count: usize) -> Self {
        Self((0..count).collect())
    }

    fn parent(&self, item: usize) -> usize {
        self.0.get(item).copied().unwrap_or(item)
    }

    fn root(&mut self, mut item: usize) -> usize {
        while self.parent(item) != item {
            let next = self.parent(self.parent(item));
            if let Some(place) = self.0.get_mut(item) {
                *place = next;
            }
            item = next;
        }
        item
    }

    fn join(&mut self, a: usize, b: usize) {
        let (a, b) = (self.root(a), self.root(b));
        // The smaller number wins, which keeps the order of the lines.
        if let Some(place) = self.0.get_mut(a.max(b)) {
            *place = a.min(b);
        }
    }
}

/// Values for each place between the edges of a grid.
#[derive(Debug, Clone)]
struct Grid<T> {
    columns: usize,
    values: Vec<T>,
}

impl<T: Copy> Grid<T> {
    fn new(rows: usize, columns: usize, value: T) -> Self {
        Self {
            columns,
            values: vec![value; rows * columns],
        }
    }

    fn get(&self, row: usize, column: usize) -> Option<T> {
        if column >= self.columns {
            return None;
        }
        self.values.get(row * self.columns + column).copied()
    }

    fn get_mut(&mut self, row: usize, column: usize) -> Option<&mut T> {
        if column >= self.columns {
            return None;
        }
        self.values.get_mut(row * self.columns + column)
    }
}

/// Sorts positions and joins those that are close together.
fn edges(positions: impl Iterator<Item = f32>, snap: f32) -> Vec<f32> {
    let mut positions: Vec<f32> = positions.collect();
    positions.sort_by(f32::total_cmp);
    positions.dedup_by(|next, kept| *next - *kept <= 2.0 * snap);
    positions
}

/// Returns the index of the place between two edges that holds a position.
fn place_of(edges: &[f32], position: f32) -> Option<usize> {
    let after = edges.partition_point(|edge| *edge <= position);
    (after > 0 && after < edges.len()).then(|| after - 1)
}

/// Returns the edge closest to a position.
fn nearest_edge(edges: &[f32], position: f32) -> usize {
    edges
        .iter()
        .enumerate()
        .min_by(|a, b| (a.1 - position).abs().total_cmp(&(b.1 - position).abs()))
        .map_or(0, |(index, _)| index)
}

/// Tells which sides along `edges` are drawn. The result has one row for each place between
/// `places` and one column for each edge.
fn borders(strokes: &[Stroke], edges: &[f32], places: &[f32], share: f32) -> Grid<bool> {
    let rows = places.len().saturating_sub(1);
    let mut covered = Grid::new(rows, edges.len(), 0.0_f32);
    for stroke in strokes {
        let edge = nearest_edge(edges, stroke.at);
        let first = places
            .partition_point(|place| *place <= stroke.from)
            .saturating_sub(1);
        for (row, side) in places.windows(2).enumerate().skip(first) {
            let [start, end] = side else {
                break;
            };
            if *start >= stroke.to {
                break;
            }
            let length = shared((stroke.from, stroke.to), (*start, *end)).max(0.0);
            if let Some(sum) = covered.get_mut(row, edge) {
                *sum += length / (end - start).max(f32::MIN_POSITIVE);
            }
        }
    }
    Grid {
        columns: covered.columns,
        values: covered.values.iter().map(|sum| *sum >= share).collect(),
    }
}

/// Reads the table drawn by a lattice. Returns the lines it does not hold.
fn read_lattice(
    lattice: &Lattice,
    lines: Vec<RawLine>,
    options: &StextOptions,
) -> (Option<RawBlock>, Vec<RawLine>) {
    let tuning = &options.tuning;
    let ends = |strokes: &[Stroke]| {
        strokes
            .iter()
            .flat_map(|stroke| [stroke.from, stroke.to])
            .fold(None, |known: Option<(f32, f32)>, end| {
                Some(known.map_or((end, end), |(low, high)| (low.min(end), high.max(end))))
            })
    };
    let (Some(wide), Some(tall)) = (ends(&lattice.across), ends(&lattice.down)) else {
        return (None, lines);
    };
    // Outer borders are often left out, so the ends of the lines count as edges too.
    let xs = lattice.down.iter().map(|stroke| stroke.at);
    let ys = lattice.across.iter().map(|stroke| stroke.at);
    let column_edges = edges(xs.chain([wide.0, wide.1]), tuning.rule_snap);
    let row_edges = edges(ys.chain([tall.0, tall.1]), tuning.rule_snap);
    let (columns, rows) = (
        column_edges.len().saturating_sub(1),
        row_edges.len().saturating_sub(1),
    );
    let is_too_large = columns
        .checked_mul(rows)
        .is_none_or(|count| count > tuning.max_table_cells);
    if columns == 0 || rows == 0 || columns * rows < 2 || is_too_large {
        return (None, lines);
    }
    // Upright sides by row and column edge; level sides by column and row edge.
    let upright = borders(
        &lattice.down,
        &column_edges,
        &row_edges,
        tuning.border_share,
    );
    let level = borders(
        &lattice.across,
        &row_edges,
        &column_edges,
        tuning.border_share,
    );
    let (mut cells, owners) = join_cells(&column_edges, &row_edges, &upright, &level);
    let area = Rect::new(wide.0, tall.0, wide.1, tall.1);
    let (touching, mut outside): (Vec<RawLine>, Vec<RawLine>) =
        lines.into_iter().partition(|line| touches(line.bbox, area));
    let mut beside = Vec::new();
    for line in &touching {
        let parts = split_line(line, &column_edges, &row_edges, &owners, tuning);
        for (owner, part) in parts {
            match owner.and_then(|owner| cells.get_mut(owner)) {
                Some(cell) => cell.lines.push(part),
                None => beside.push(part),
            }
        }
    }
    let filled = cells.iter().filter(|cell| !cell.lines.is_empty()).count();
    let is_table = filled >= 2
        && cells.iter().any(|cell| cell.column_span < columns)
        && filled as f32 >= tuning.table_filled_share * cells.len() as f32;
    if !is_table {
        outside.extend(touching);
        return (None, outside);
    }
    outside.extend(beside);
    let mut table = RawTable {
        kind: TableKind::Ruled,
        column_edges,
        row_edges,
        header_rows: 0,
        cells,
    };
    split_rows(&mut table, &upright, &level, options);
    table.header_rows = heavy_rows(&table);
    (Some(finish(table)), outside)
}

/// Makes a cell of each group of places without a border between them. Also returns the index of
/// the cell at each place.
fn join_cells(
    column_edges: &[f32],
    row_edges: &[f32],
    upright: &Grid<bool>,
    level: &Grid<bool>,
) -> (Vec<RawCell>, Grid<Option<usize>>) {
    let columns = column_edges.len().saturating_sub(1);
    let rows = row_edges.len().saturating_sub(1);
    let mut owners: Grid<Option<usize>> = Grid::new(rows, columns, None);
    let mut cells: Vec<RawCell> = Vec::new();
    for row in 0..rows {
        for column in 0..columns {
            let is_free = |row: usize, column: usize| owners.get(row, column) == Some(None);
            let is_open_right = |row: usize, edge: usize| upright.get(row, edge) == Some(false);
            if !is_free(row, column) {
                continue;
            }
            let mut column_end = column + 1;
            while is_free(row, column_end) && is_open_right(row, column_end) {
                column_end += 1;
            }
            let mut row_end = row + 1;
            while (column..column_end)
                .all(|c| is_free(row_end, c) && level.get(c, row_end) == Some(false))
                && (column + 1..column_end).all(|edge| is_open_right(row_end, edge))
            {
                row_end += 1;
            }
            let edge = |edges: &[f32], index: usize| edges.get(index).copied().unwrap_or(0.0);
            let bbox = Rect::new(
                edge(column_edges, column),
                edge(row_edges, row),
                edge(column_edges, column_end),
                edge(row_edges, row_end),
            );
            for r in row..row_end {
                for c in column..column_end {
                    if let Some(owner) = owners.get_mut(r, c) {
                        *owner = Some(cells.len());
                    }
                }
            }
            cells.push(RawCell {
                row,
                column,
                row_span: row_end - row,
                column_span: column_end - column,
                bbox,
                lines: Vec::new(),
            });
        }
    }
    (cells, owners)
}

/// Splits a line where it passes from one cell to another.
fn split_line(
    line: &RawLine,
    column_edges: &[f32],
    row_edges: &[f32],
    owners: &Grid<Option<usize>>,
    tuning: &Tuning,
) -> Vec<(Option<usize>, RawLine)> {
    // The middle of the letters decides, since accents and descenders may touch a border.
    let Some(row) = place_of(row_edges, line.v - 0.25 * line.size) else {
        return vec![(None, line.clone())];
    };
    let owner = |raw: &RawChar| {
        let area = raw.ch.quad.bounds();
        let column = place_of(column_edges, f32::midpoint(area.x0, area.x1))?;
        owners.get(row, column).flatten()
    };
    let owned: Vec<Option<usize>> = line.chars.iter().map(owner).collect();
    let mut parts = Vec::new();
    let mut start = 0;
    for run in owned.chunk_by(|a, b| a == b) {
        let end = start + run.len();
        let chars = line.chars.get(start..end).unwrap_or_default();
        if let (Some(owner), Some(part)) = (run.first(), part_of(line, chars, tuning)) {
            parts.push((*owner, part));
        }
        start = end;
    }
    parts
}

/// Splits rows that hold several aligned lines of text into rows of their own.
fn split_rows(
    table: &mut RawTable,
    upright: &Grid<bool>,
    level: &Grid<bool>,
    options: &StextOptions,
) {
    let rows = table.row_edges.len().saturating_sub(1);
    // Baselines at which each row is split into more rows; empty for a row that stays whole.
    let mut baselines: Vec<Vec<f32>> = vec![Vec::new(); rows];
    let mut in_row: Vec<Vec<&RawCell>> = vec![Vec::new(); rows];
    for cell in &table.cells {
        if let Some(row) = in_row.get_mut(cell.row)
            && cell.row_span == 1
            && !cell.lines.is_empty()
        {
            row.push(cell);
        }
    }
    for (cells, split) in in_row.iter().zip(&mut baselines) {
        let is_bordered = cells.iter().all(|cell| {
            let ends = cell.column..cell.column + cell.column_span;
            upright.get(cell.row, ends.start) == Some(true)
                && upright.get(cell.row, ends.end) == Some(true)
                && (ends.start..ends.end).all(|column| {
                    level.get(column, cell.row) == Some(true)
                        && level.get(column, cell.row + 1) == Some(true)
                })
        });
        if is_bordered && options.tables.vertically_collapse_bordered_cells {
            continue;
        }
        let least = if is_bordered {
            SPLIT_BORDERED
        } else {
            SPLIT_OPEN
        };
        if let Some(found) = aligned_baselines(cells).filter(|found| found.len() >= least) {
            *split = found;
        }
    }
    if baselines.iter().all(Vec::is_empty) {
        return;
    }
    // Number of the first new row for each old one, and one more for the end.
    let mut starts = Vec::with_capacity(rows + 1);
    let mut row_edges: Vec<f32> = Vec::new();
    for (index, split) in baselines.iter().enumerate() {
        starts.push(row_edges.len());
        row_edges.extend(table.row_edges.get(index));
        row_edges.extend(split.windows(2).map(|pair| match pair {
            // Letters reach farther above their baseline than below it.
            [upper, lower] => upper + (lower - upper) * 0.3,
            _ => 0.0,
        }));
    }
    starts.push(row_edges.len());
    row_edges.extend(table.row_edges.last());
    let start_of = |row: usize| starts.get(row).copied().unwrap_or(0);
    let mut cells = Vec::with_capacity(table.cells.len());
    for mut cell in std::mem::take(&mut table.cells) {
        let split = baselines
            .get(cell.row)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let row = start_of(cell.row);
        let row_end = start_of(cell.row + cell.row_span);
        if split.is_empty() || cell.row_span > 1 || cell.lines.is_empty() {
            (cell.row, cell.row_span) = (row, row_end - row);
            cells.push(cell);
            continue;
        }
        let mut lines: Vec<Vec<RawLine>> = vec![Vec::new(); split.len()];
        for line in std::mem::take(&mut cell.lines) {
            if let Some(place) = lines.get_mut(nearest_edge(split, line.v)) {
                place.push(line);
            }
        }
        for (offset, lines) in lines.into_iter().enumerate() {
            let y = |index: usize| row_edges.get(index).copied().unwrap_or(cell.bbox.y1);
            cells.push(RawCell {
                row: row + offset,
                row_span: 1,
                bbox: Rect::new(
                    cell.bbox.x0,
                    y(row + offset),
                    cell.bbox.x1,
                    y(row + offset + 1),
                ),
                lines,
                ..cell
            });
        }
    }
    cells.sort_by_key(|cell| (cell.row, cell.column));
    table.cells = cells;
    table.row_edges = row_edges;
}

/// Returns the baselines that all cells of a row share, if there are at least two cells.
fn aligned_baselines(cells: &[&RawCell]) -> Option<Vec<f32>> {
    let baselines = |cell: &RawCell| {
        let mut found: Vec<f32> = cell.lines.iter().map(|line| line.v).collect();
        found.sort_by(f32::total_cmp);
        found
    };
    let (first, others) = cells.split_first()?;
    let size = first.lines.first()?.size;
    let expected = baselines(first);
    let is_same = |cell: &&RawCell| {
        let found = baselines(cell);
        found.len() == expected.len()
            && found
                .iter()
                .zip(&expected)
                .all(|(a, b)| (a - b).abs() <= 0.3 * size)
    };
    let are_apart = expected
        .windows(2)
        .all(|pair| matches!(pair, [a, b] if b - a > 0.5 * size));
    (!others.is_empty() && are_apart && others.iter().all(is_same)).then_some(expected)
}

/// Returns 1 if the first row is bold and the next one is not, 0 otherwise.
fn heavy_rows(table: &RawTable) -> usize {
    let is_heavy = |row: usize| {
        let mut letters = table
            .cells
            .iter()
            .filter(|cell| cell.row == row)
            .flat_map(|cell| &cell.lines)
            .flat_map(|line| &line.chars)
            .filter(|raw| !raw.ch.c.is_whitespace())
            .peekable();
        letters.peek().is_some() && letters.all(|raw| raw.ch.style.contains(Style::BOLD))
    };
    usize::from(is_heavy(0) && !is_heavy(1))
}

fn finish(table: RawTable) -> RawBlock {
    let area = |edges: &[f32]| match (edges.first(), edges.last()) {
        (Some(first), Some(last)) => (*first, *last),
        _ => (0.0, 0.0),
    };
    let (x0, x1) = area(&table.column_edges);
    let (y0, y1) = area(&table.row_edges);
    let lines = || table.cells.iter().flat_map(|cell| &cell.lines);
    RawBlock {
        bbox: Rect::new(x0, y0, x1, y1),
        node: lines().next().map_or(0, |line| line.node),
        seq: lines().map(|line| line.seq).min().unwrap_or(0),
        content: RawContent::Table(table),
    }
}

/// Lines side by side.
#[derive(Debug)]
struct Row {
    v: f32,
    size: f32,
    /// Lines from left to right.
    lines: Vec<RawLine>,
}

impl Row {
    fn cover(&self, tuning: &Tuning) -> Cover {
        let mut cover = Cover::default();
        for line in &self.lines {
            let span = Span {
                width: line.width_in_em(),
                ..Span::new(line.bbox.x0, line.bbox.x1)
            };
            cover.add(span, tuning.column_gap * 0.5 * self.size);
        }
        cover
    }
}

/// Finds tables by columns of aligned text. Returns the lines they do not hold.
fn find_aligned(
    mut lines: Vec<RawLine>,
    rules: &[Stroke],
    tuning: &Tuning,
    cancel: &CancelToken,
) -> Result<(Vec<RawBlock>, Vec<RawLine>), Cancelled> {
    lines.sort_by(|a, b| a.v.total_cmp(&b.v));
    let mut rows: Vec<Row> = Vec::new();
    for line in lines {
        match rows.last_mut() {
            Some(row) if line.v - row.v <= 0.5 * row.size.min(line.size) => row.lines.push(line),
            _ => rows.push(Row {
                v: line.v,
                size: line.size,
                lines: vec![line],
            }),
        }
    }
    let mut tables = Vec::new();
    let mut rest = Vec::new();
    let mut group: Vec<Row> = Vec::new();
    let mut cover = Cover::default();
    let mut close = |group: &mut Vec<Row>| {
        let (table, others) = read_aligned(std::mem::take(group), rules, tuning);
        tables.extend(table);
        rest.extend(others);
    };
    for mut row in rows {
        cancel.check()?;
        row.lines.sort_by(|a, b| a.bbox.x0.total_cmp(&b.bbox.x0));
        let own = row.cover(tuning);
        if let Some(last) = group.last() {
            let joined = cover.union(&own, tuning.column_gap * 0.5 * row.size);
            let is_near = row.v - last.v <= tuning.table_row_gap * row.size.max(last.size);
            if is_near && joined.spans().len() >= 2 {
                cover = joined;
                group.push(row);
                continue;
            }
            close(&mut group);
        }
        if own.spans().len() >= 2 {
            cover = own;
            group.push(row);
        } else {
            // A row with one line starts no table.
            group.push(row);
            close(&mut group);
        }
    }
    close(&mut group);
    Ok((tables, rest))
}

/// Makes a table of rows whose columns line up, if they look like one.
fn read_aligned(
    mut rows: Vec<Row>,
    rules: &[Stroke],
    tuning: &Tuning,
) -> (Option<RawBlock>, Vec<RawLine>) {
    let mut rest: Vec<RawLine> = Vec::new();
    let mut frame = surrounding_rules(&rows, rules);
    if frame.is_none() {
        // Without a line below, a last row with text in one column is what follows the table.
        while rows.last().is_some_and(|row| row.lines.len() < 2) {
            rest.extend(rows.pop().into_iter().flat_map(|row| row.lines));
        }
        frame = surrounding_rules(&rows, rules);
    }
    let columns = columns_of(&rows, tuning);
    if !is_table(&rows, &columns, frame.is_some(), tuning) {
        rest.extend(rows.into_iter().flat_map(|row| row.lines));
        return (None, rest);
    }
    let column_edges = edges_between(&columns);
    let mut cells: Vec<RawCell> = Vec::new();
    let mut starts: Vec<(f32, f32)> = Vec::new();
    let mut header_rows = 0;
    let mut last_count = 0;
    let first_inner = frame.and_then(|frame| {
        rules
            .iter()
            .map(|rule| rule.at)
            .find(|at| *at > frame.0 + tuning.rule_snap && *at < frame.1 - tuning.rule_snap)
    });
    for row in rows {
        let (top, bottom) = row
            .lines
            .iter()
            .fold((f32::INFINITY, f32::NEG_INFINITY), |(top, bottom), line| {
                (top.min(line.bbox.y0), bottom.max(line.bbox.y1))
            });
        let count = row.lines.len();
        let is_first_empty = row.lines.first().is_some_and(|line| {
            columns
                .first()
                .is_some_and(|column| line.bbox.x0 >= column.end)
        });
        // A row that lacks its first column and others continues the cells above it.
        let continues = is_first_empty
            && count < last_count
            && count < columns.len().saturating_sub(1).max(2)
            && !starts.is_empty();
        if continues {
            if let Some(last) = starts.last_mut() {
                last.1 = last.1.max(bottom);
            }
        } else {
            starts.push((top, bottom));
            last_count = count;
        }
        let index = starts.len() - 1;
        if first_inner.is_some_and(|at| row.v <= at) {
            header_rows = index + 1;
        }
        for line in row.lines {
            add_to_row(&mut cells, line, index, &columns);
        }
    }
    let mut row_edges: Vec<f32> = Vec::with_capacity(starts.len() + 1);
    row_edges.extend(starts.first().map(|(top, _)| *top));
    row_edges.extend(starts.windows(2).map(|pair| match pair {
        [above, below] => f32::midpoint(above.1, below.0),
        _ => 0.0,
    }));
    row_edges.extend(starts.last().map(|(_, bottom)| *bottom));
    for cell in &mut cells {
        let x = |index: usize| column_edges.get(index).copied().unwrap_or(0.0);
        let y = |index: usize| row_edges.get(index).copied().unwrap_or(0.0);
        cell.bbox = Rect::new(
            x(cell.column),
            y(cell.row),
            x(cell.column + cell.column_span),
            y(cell.row + 1),
        );
    }
    cells.sort_by_key(|cell| (cell.row, cell.column));
    let mut table = RawTable {
        kind: if frame.is_some() {
            TableKind::PartlyRuled
        } else {
            TableKind::Unruled
        },
        column_edges,
        row_edges,
        header_rows: 0,
        cells,
    };
    table.header_rows = if header_rows < starts.len() && header_rows > 0 {
        header_rows
    } else {
        heavy_rows(&table)
    };
    (Some(finish(table)), rest)
}

/// Returns the positions of the lines drawn above and below some rows.
fn surrounding_rules(rows: &[Row], rules: &[Stroke]) -> Option<(f32, f32)> {
    let (first, last) = (rows.first()?, rows.last()?);
    let (x0, x1) = rows
        .iter()
        .flat_map(|row| &row.lines)
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(x0, x1), line| {
            (x0.min(line.bbox.x0), x1.max(line.bbox.x1))
        });
    let covers = |rule: &&Stroke| shared((rule.from, rule.to), (x0, x1)) >= RULE_COVER * (x1 - x0);
    let above = rules
        .iter()
        .filter(covers)
        .rfind(|rule| rule.at < first.v)
        .filter(|rule| first.v - rule.at <= RULE_DISTANCE * first.size)?;
    let below = rules
        .iter()
        .filter(covers)
        .find(|rule| rule.at > last.v)
        .filter(|rule| rule.at - last.v <= RULE_DISTANCE * last.size)?;
    Some((above.at, below.at))
}

/// Finds the columns from the rows that have as many lines as most, so that headings over several
/// columns do not join them.
fn columns_of(rows: &[Row], tuning: &Tuning) -> Vec<Span> {
    let mut counts: Vec<usize> = rows.iter().map(|row| row.lines.len()).collect();
    counts.sort_unstable();
    let usual = counts.get(counts.len() / 2).copied().unwrap_or(0).max(2);
    let mut cover = Cover::default();
    for row in rows.iter().filter(|row| row.lines.len() >= usual) {
        cover = cover.union(&row.cover(tuning), tuning.column_gap * 0.5 * row.size);
    }
    cover.spans().to_vec()
}

fn is_table(rows: &[Row], columns: &[Span], is_framed: bool, tuning: &Tuning) -> bool {
    let least = if is_framed { 2 } else { tuning.table_min_rows };
    let complete = rows.iter().filter(|row| row.lines.len() >= 2).count();
    if columns.len() < 2
        || rows.len() < least
        || (complete as f32) < COMPLETE_ROWS * rows.len() as f32
        || columns
            .len()
            .checked_mul(rows.len())
            .is_none_or(|count| count > tuning.max_table_cells)
    {
        return false;
    }
    let in_column = |column: &Span| {
        let (start, end) = (column.start, column.end);
        rows.iter()
            .flat_map(|row| &row.lines)
            .filter(move |line| line.bbox.x0 >= start && line.bbox.x1 <= end)
    };
    let is_prose = |column: &Span| {
        let width = column.end - column.start;
        let lines = in_column(column).count();
        let full = in_column(column)
            .filter(|line| line.bbox.width() >= FULL_LINE * width)
            .count();
        let average = column.line_width();
        average >= tuning.table_prose_width
            || (average >= tuning.column_min_width && full as f32 > FULL_LINES * lines as f32)
    };
    // Two columns of which the first holds numbers or bullets are a list.
    let is_list = columns.len() == 2
        && columns.first().is_some_and(|column| {
            let labels = in_column(column).filter(|line| is_label(line)).count();
            2 * labels > in_column(column).count()
        });
    !columns.iter().all(is_prose) && !is_list
}

/// Returns `true` for a line that only holds the number or bullet of a list item.
fn is_label(line: &RawLine) -> bool {
    /// Longest label, such as `[123]`.
    const LONGEST: usize = 6;
    let count = line.letters().count();
    line.letters().next_back().is_some_and(|last| {
        count <= LONGEST && matches!(last, '.' | ')' | ']' | ':')
            || count == 1 && !last.is_alphanumeric()
    })
}

/// Returns the edges of columns, halfway between neighbors.
fn edges_between(columns: &[Span]) -> Vec<f32> {
    let mut edges = Vec::with_capacity(columns.len() + 1);
    edges.extend(columns.first().map(|column| column.start));
    edges.extend(columns.windows(2).map(|pair| match pair {
        [left, right] => f32::midpoint(left.end, right.start),
        _ => 0.0,
    }));
    edges.extend(columns.last().map(|column| column.end));
    edges
}

/// Puts a line into the cell of the columns it touches.
fn add_to_row(cells: &mut Vec<RawCell>, line: RawLine, row: usize, columns: &[Span]) {
    let is_under =
        |column: &Span| shared((column.start, column.end), (line.bbox.x0, line.bbox.x1)) > 0.0;
    let first = columns.iter().position(is_under).unwrap_or_else(|| {
        // The line lies between two columns or outside all of them.
        columns
            .partition_point(|column| column.start <= line.bbox.x0)
            .saturating_sub(1)
    });
    let last = columns.iter().rposition(is_under).unwrap_or(first);
    let known = cells
        .iter_mut()
        .rev()
        .take_while(|cell| cell.row == row)
        .find(|cell| cell.column <= last && first < cell.column + cell.column_span);
    match known {
        Some(cell) => {
            let end = (cell.column + cell.column_span).max(last + 1);
            cell.column = cell.column.min(first);
            cell.column_span = end - cell.column;
            cell.lines.push(line);
        }
        None => cells.push(RawCell {
            row,
            column: first,
            row_span: 1,
            column_span: last + 1 - first,
            bbox: line.bbox,
            lines: vec![line],
        }),
    }
}
