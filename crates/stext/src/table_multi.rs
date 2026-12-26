//! Multi-strategy scored table detection (`E-36`), running header/footer detection and stripping
//! (`E-43`), and structure-tree attached `MathML` extraction (`E-40`).

use std::collections::{BTreeMap, BTreeSet};

use rupdf_core::{Point, Rect};
use rupdf_display::{MetatextKind, StructureRole};

use crate::frame::touches;
use crate::{
    Block, BlockContent, Cell, Line, StructureBlock, StructureId, Style, Table, TableKind,
    TextBlock, TextChar, TextPage, TextRole,
};

// =========================================================================
// E-36: Multi-Strategy Scored Table Detection
// =========================================================================

/// Strategy used by [`detect_tables_with_strategy`] to locate tabular structures on a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum TableStrategy {
    /// Detect tables strictly from drawn horizontal and vertical vector ruling lines.
    Lattice,
    /// Detect borderless tables from aligned whitespace-separated text columns.
    Stream,
    /// Detect tables arranged on a regular Cartesian cell grid (including split single-line rows).
    Grid,
    /// Combine horizontal/vertical ruling lines with whitespace column alignment.
    Hybrid,
    /// Run every strategy, score all candidates via [`score_table`], and pick the highest-scoring
    /// non-overlapping tables.
    #[default]
    Auto,
}

/// Quality metrics for a detected [`Table`], with every component normalized to `[0.0, 1.0]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TableQualityScore {
    /// Weighted aggregate quality score in `[0.0, 1.0]`.
    pub overall: f32,
    /// Column edge alignment consistency across rows in `[0.0, 1.0]`.
    pub alignment: f32,
    /// Fraction of grid slots populated with non-empty text in `[0.0, 1.0]`.
    pub completeness: f32,
    /// Fraction of table edges corroborated by drawn ruling vectors in `[0.0, 1.0]`.
    pub ruling_support: f32,
    /// Uniformity of row heights and column widths across the grid in `[0.0, 1.0]`.
    pub regularity: f32,
}

/// A detected [`Table`] paired with the [`TableStrategy`] that produced it and its
/// [`TableQualityScore`].
#[derive(Debug, Clone)]
pub struct ScoredTable {
    /// The detected table structure.
    pub table: Table,
    /// Strategy that produced this table.
    pub strategy: TableStrategy,
    /// Normalized quality metrics for this table.
    pub score: TableQualityScore,
}

/// Evaluates the structural quality of `table` against `page`, returning scores clamped to
/// `[0.0, 1.0]`.
#[must_use]
pub fn score_table(table: &Table, page: &TextPage) -> TableQualityScore {
    let rows = table.rows();
    let cols = table.columns();
    if rows == 0 || cols == 0 {
        return TableQualityScore {
            overall: 0.0,
            alignment: 0.0,
            completeness: 0.0,
            ruling_support: 0.0,
            regularity: 0.0,
        };
    }

    // 1. Completeness: share of logical (row, col) grid slots backed by non-empty text.
    let mut populated = vec![false; rows * cols];
    for cell in &table.cells {
        let has_content = cell_has_text(cell, page);
        if !has_content {
            continue;
        }
        let r_end = ((cell.row + cell.row_span) as usize).min(rows);
        let c_end = ((cell.column + cell.column_span) as usize).min(cols);
        for r in (cell.row as usize)..r_end {
            for c in (cell.column as usize)..c_end {
                populated[r * cols + c] = true;
            }
        }
    }
    let filled_slots = populated.iter().filter(|&&flag| flag).count();
    let completeness = (filled_slots as f32 / (rows * cols) as f32).clamp(0.0, 1.0);

    // 2. Alignment: per-column consistency of left, right, or center text alignment.
    let mut col_scores = Vec::with_capacity(cols);
    for col in 0..cols {
        let mut lefts = Vec::new();
        let mut rights = Vec::new();
        let mut centers = Vec::new();
        let col_width = (table.column_edges[col + 1] - table.column_edges[col]).max(1.0);
        for cell in &table.cells {
            if cell.column as usize == col
                && cell.column_span == 1
                && let Some(tb) = cell_text_bbox(cell, page)
            {
                lefts.push(tb.x0);
                rights.push(tb.x1);
                centers.push(f32::midpoint(tb.x0, tb.x1));
            }
        }
        if lefts.len() < 2 {
            col_scores.push(if lefts.is_empty() { 0.0 } else { 0.8 });
            continue;
        }
        let best_spread = spread_metric(&lefts)
            .min(spread_metric(&rights))
            .min(spread_metric(&centers));
        let score = (1.0 - (best_spread / (col_width * 0.5).max(6.0))).clamp(0.0, 1.0);
        col_scores.push(score);
    }
    let alignment = if col_scores.is_empty() {
        0.0
    } else {
        (col_scores.iter().sum::<f32>() / col_scores.len() as f32).clamp(0.0, 1.0)
    };

    // 3. Ruling support: corroborate row/column edges with VectorBlock rules on the page.
    let (h_rules, v_rules) = collect_page_rules(page);
    let total_edges = table.row_edges.len() + table.column_edges.len();
    let table_box = table_bbox(table);
    let mut matched_edges = 0_usize;
    let snap = 4.0_f32;
    for &ry in &table.row_edges {
        if h_rules.iter().any(|r| {
            (r.at - ry).abs() <= snap
                && r.to >= table_box.x0 - snap
                && r.from <= table_box.x1 + snap
        }) {
            matched_edges += 1;
        }
    }
    for &cx in &table.column_edges {
        if v_rules.iter().any(|r| {
            (r.at - cx).abs() <= snap
                && r.to >= table_box.y0 - snap
                && r.from <= table_box.y1 + snap
        }) {
            matched_edges += 1;
        }
    }
    let geometric_ruling = if total_edges > 0 {
        (matched_edges as f32 / total_edges as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let kind_prior = match table.kind {
        TableKind::Ruled => 0.85,
        TableKind::PartlyRuled => 0.5,
        TableKind::Unruled => 0.0,
    };
    let ruling_support = geometric_ruling.max(kind_prior).clamp(0.0, 1.0);

    // 4. Regularity: row height uniformity + multi-row/multi-column bonus.
    let row_heights: Vec<f32> = table
        .row_edges
        .windows(2)
        .map(|w| (w[1] - w[0]).max(0.0))
        .collect();
    let mean_h = row_heights.iter().sum::<f32>() / row_heights.len().max(1) as f32;
    let height_uniformity = if mean_h > 0.0 && row_heights.len() >= 2 {
        let var = row_heights
            .iter()
            .map(|&h| {
                let d = h - mean_h;
                d * d
            })
            .sum::<f32>()
            / row_heights.len() as f32;
        let cv = var.sqrt() / mean_h;
        (1.0 - cv * 0.5).clamp(0.0, 1.0)
    } else {
        0.5
    };
    let shape_bonus = if rows >= 2 && cols >= 2 { 1.0 } else { 0.5 };
    let regularity = (0.7 * height_uniformity + 0.3 * shape_bonus).clamp(0.0, 1.0);

    let overall =
        (0.30 * alignment + 0.30 * completeness + 0.15 * ruling_support + 0.25 * regularity)
            .clamp(0.0, 1.0);

    TableQualityScore {
        overall,
        alignment,
        completeness,
        ruling_support,
        regularity,
    }
}

/// Detects tables on `page` using `strategy` and returns each candidate with its
/// [`TableQualityScore`].
#[must_use]
pub fn detect_tables_with_strategy(page: &TextPage, strategy: TableStrategy) -> Vec<ScoredTable> {
    match strategy {
        TableStrategy::Lattice => detect_lattice(page),
        TableStrategy::Stream => detect_stream(page),
        TableStrategy::Grid => detect_grid(page),
        TableStrategy::Hybrid => detect_hybrid(page),
        TableStrategy::Auto => {
            let mut candidates = Vec::new();
            candidates.extend(detect_lattice(page));
            candidates.extend(detect_hybrid(page));
            candidates.extend(detect_stream(page));
            candidates.extend(detect_grid(page));

            // Sort best score first; prefer Lattice > Hybrid > Stream > Grid on ties.
            candidates.sort_by(|a, b| {
                b.score
                    .overall
                    .total_cmp(&a.score.overall)
                    .then_with(|| strategy_priority(a.strategy).cmp(&strategy_priority(b.strategy)))
            });

            let mut selected: Vec<ScoredTable> = Vec::new();
            for cand in candidates {
                let box_a = table_bbox(&cand.table);
                let overlaps = selected.iter().any(|kept| {
                    let box_b = table_bbox(&kept.table);
                    let inter = box_a.intersect(box_b);
                    let inter_area = inter.width() * inter.height();
                    let min_area = (box_a.width() * box_a.height())
                        .min(box_b.width() * box_b.height())
                        .max(1.0);
                    inter_area / min_area > 0.3
                });
                if !overlaps {
                    selected.push(cand);
                }
            }

            selected.sort_by(|a, b| {
                let ba = table_bbox(&a.table);
                let bb = table_bbox(&b.table);
                ba.y0
                    .total_cmp(&bb.y0)
                    .then_with(|| ba.x0.total_cmp(&bb.x0))
            });
            selected
        }
    }
}

const fn strategy_priority(strategy: TableStrategy) -> u8 {
    match strategy {
        TableStrategy::Lattice => 0,
        TableStrategy::Hybrid => 1,
        TableStrategy::Stream => 2,
        TableStrategy::Grid => 3,
        TableStrategy::Auto => 4,
    }
}

/// Strategy 1: Lattice -- ruled tables from existing ruled grids or `VectorBlock` rule grids.
fn detect_lattice(page: &TextPage) -> Vec<ScoredTable> {
    let mut out = Vec::new();

    for table in page.tables() {
        if table.kind == TableKind::Ruled {
            out.push(ScoredTable {
                score: score_table(table, page),
                table: table.clone(),
                strategy: TableStrategy::Lattice,
            });
        }
    }

    let (h_rules, v_rules) = collect_page_rules(page);
    if h_rules.len() >= 2 && v_rules.len() >= 2 {
        let mut ys: Vec<f32> = h_rules.iter().map(|r| r.at).collect();
        let mut xs: Vec<f32> = v_rules.iter().map(|r| r.at).collect();
        dedup_coords(&mut ys, 3.0);
        dedup_coords(&mut xs, 3.0);
        if ys.len() >= 3 && xs.len() >= 3 {
            let table = build_table_from_edges(page, xs, ys, TableKind::Ruled);
            if table_nonempty_cells(&table, page) >= 2 && !already_covered(&out, &table) {
                let score = score_table(&table, page);
                out.push(ScoredTable {
                    table,
                    strategy: TableStrategy::Lattice,
                    score,
                });
            }
        }
    }

    out
}

/// Strategy 2: Stream -- borderless column clustering from text-line / word whitespace gaps.
fn detect_stream(page: &TextPage) -> Vec<ScoredTable> {
    let mut out = Vec::new();

    for table in page.tables() {
        if table.kind == TableKind::Unruled {
            out.push(ScoredTable {
                score: score_table(table, page),
                table: table.clone(),
                strategy: TableStrategy::Stream,
            });
        }
    }

    let fragments = collect_text_fragments(page);
    if let Some(table) = cluster_stream_fragments(page, &fragments, TableKind::Unruled)
        && !already_covered(&out, &table)
    {
        let score = score_table(&table, page);
        out.push(ScoredTable {
            table,
            strategy: TableStrategy::Stream,
            score,
        });
    }

    out
}

/// Strategy 3: Grid -- regular Cartesian projection splitting using wide inter-column gaps.
fn detect_grid(page: &TextPage) -> Vec<ScoredTable> {
    let mut out = Vec::new();
    let fragments = collect_text_fragments(page);
    if fragments.len() < 4 {
        return out;
    }

    let rows = group_fragments_into_rows(&fragments);
    let multi_col_rows: Vec<&Vec<TextFragment>> =
        rows.iter().filter(|row| row.len() >= 2).collect();
    if multi_col_rows.len() < 2 {
        return out;
    }

    // Build X projection intervals across all multi-column rows and find consistent vertical gutters.
    let mut intervals: Vec<(f32, f32)> = multi_col_rows
        .iter()
        .flat_map(|row| row.iter().map(|f| (f.bbox.x0, f.bbox.x1)))
        .collect();
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut merged: Vec<(f32, f32)> = Vec::new();
    for (x0, x1) in intervals {
        match merged.last_mut() {
            Some(last) if x0 <= last.1 + 2.0 => last.1 = last.1.max(x1),
            _ => merged.push((x0, x1)),
        }
    }
    if merged.len() < 2 {
        return out;
    }

    let mut col_edges = Vec::with_capacity(merged.len() + 1);
    col_edges.push(merged[0].0);
    for pair in merged.windows(2) {
        col_edges.push(f32::midpoint(pair[0].1, pair[1].0));
    }
    if let Some(last) = merged.last() {
        col_edges.push(last.1);
    }

    let mut row_edges = Vec::with_capacity(multi_col_rows.len() + 1);
    for (idx, row) in multi_col_rows.iter().enumerate() {
        let y0 = row.iter().map(|f| f.bbox.y0).fold(f32::INFINITY, f32::min);
        let y1 = row
            .iter()
            .map(|f| f.bbox.y1)
            .fold(f32::NEG_INFINITY, f32::max);
        if idx == 0 {
            row_edges.push(y0);
        } else if let Some(prev_end) = row_edges.last_mut() {
            *prev_end = f32::midpoint(*prev_end, y0);
        }
        row_edges.push(y1);
    }

    let table = build_table_from_edges(page, col_edges, row_edges, TableKind::Unruled);
    if table_nonempty_cells(&table, page) >= 4 {
        let score = score_table(&table, page);
        out.push(ScoredTable {
            table,
            strategy: TableStrategy::Grid,
            score,
        });
    }
    out
}

/// Strategy 4: Hybrid -- combines horizontal/vertical rules with whitespace column alignment.
fn detect_hybrid(page: &TextPage) -> Vec<ScoredTable> {
    let mut out = Vec::new();

    for table in page.tables() {
        if table.kind == TableKind::PartlyRuled {
            out.push(ScoredTable {
                score: score_table(table, page),
                table: table.clone(),
                strategy: TableStrategy::Hybrid,
            });
        }
    }

    let (h_rules, _) = collect_page_rules(page);
    if h_rules.len() >= 2 {
        let y_min = h_rules.iter().map(|r| r.at).fold(f32::INFINITY, f32::min);
        let y_max = h_rules
            .iter()
            .map(|r| r.at)
            .fold(f32::NEG_INFINITY, f32::max);
        let x_min = h_rules.iter().map(|r| r.from).fold(f32::INFINITY, f32::min);
        let x_max = h_rules
            .iter()
            .map(|r| r.to)
            .fold(f32::NEG_INFINITY, f32::max);
        let region = Rect::new(x_min - 4.0, y_min - 16.0, x_max + 4.0, y_max + 16.0);
        let inside: Vec<TextFragment> = collect_text_fragments(page)
            .into_iter()
            .filter(|f| touches(f.bbox, region))
            .collect();
        if let Some(table) = cluster_stream_fragments(page, &inside, TableKind::PartlyRuled)
            && !already_covered(&out, &table)
        {
            let score = score_table(&table, page);
            out.push(ScoredTable {
                table,
                strategy: TableStrategy::Hybrid,
                score,
            });
        }
    }

    out
}

#[derive(Debug, Clone)]
struct AxisRule {
    at: f32,
    from: f32,
    to: f32,
}

fn collect_page_rules(page: &TextPage) -> (Vec<AxisRule>, Vec<AxisRule>) {
    let mut horiz = Vec::new();
    let mut vert = Vec::new();
    for block in page.all_blocks() {
        if let BlockContent::Vector(vec_block) = &block.content {
            let b = block.bbox;
            let w = b.width();
            let h = b.height();
            if w >= 12.0 && h <= 3.0 {
                horiz.push(AxisRule {
                    at: f32::midpoint(b.y0, b.y1),
                    from: b.x0,
                    to: b.x1,
                });
            } else if h >= 12.0 && w <= 3.0 {
                vert.push(AxisRule {
                    at: f32::midpoint(b.x0, b.x1),
                    from: b.y0,
                    to: b.y1,
                });
            } else if vec_block.is_rectangle && w >= 12.0 && h >= 8.0 {
                horiz.push(AxisRule {
                    at: b.y0,
                    from: b.x0,
                    to: b.x1,
                });
                horiz.push(AxisRule {
                    at: b.y1,
                    from: b.x0,
                    to: b.x1,
                });
                vert.push(AxisRule {
                    at: b.x0,
                    from: b.y0,
                    to: b.y1,
                });
                vert.push(AxisRule {
                    at: b.x1,
                    from: b.y0,
                    to: b.y1,
                });
            }
        }
    }
    (horiz, vert)
}

#[derive(Debug, Clone)]
struct TextFragment {
    bbox: Rect,
}

/// Splits each page line into column-level text fragments separated by wide horizontal gaps
/// (`>= 1.5 * font_size`).
fn collect_text_fragments(page: &TextPage) -> Vec<TextFragment> {
    let mut out = Vec::new();
    for line in page.lines() {
        let chars = page.line_chars(line);
        if chars.is_empty() {
            continue;
        }
        let gap_threshold = (line.size * 1.5).max(10.0);
        let mut cur_box = Rect::INVALID;
        let mut prev_x1: Option<f32> = None;

        for ch in chars {
            if ch.c.is_whitespace() {
                continue;
            }
            let cb = ch.quad.bounds();
            if let Some(px1) = prev_x1
                && cb.x0 - px1 >= gap_threshold
                && cur_box.is_valid()
            {
                out.push(TextFragment { bbox: cur_box });
                cur_box = Rect::INVALID;
            }
            cur_box = cur_box.enclose(cb);
            prev_x1 = Some(cb.x1);
        }
        if cur_box.is_valid() {
            out.push(TextFragment { bbox: cur_box });
        }
    }
    out
}

fn group_fragments_into_rows(fragments: &[TextFragment]) -> Vec<Vec<TextFragment>> {
    let mut sorted = fragments.to_vec();
    sorted.sort_by(|a, b| {
        a.bbox
            .y0
            .total_cmp(&b.bbox.y0)
            .then_with(|| a.bbox.x0.total_cmp(&b.bbox.x0))
    });

    let mut rows: Vec<Vec<TextFragment>> = Vec::new();
    for frag in sorted {
        let mid_y = f32::midpoint(frag.bbox.y0, frag.bbox.y1);
        let placed = rows.last_mut().is_some_and(|row| {
            let ref_box = row[0].bbox;
            let tol = (ref_box.height() * 0.6).max(4.0);
            (mid_y - f32::midpoint(ref_box.y0, ref_box.y1)).abs() <= tol
        });
        if placed {
            if let Some(row) = rows.last_mut() {
                row.push(frag);
            }
        } else {
            rows.push(vec![frag]);
        }
    }
    for row in &mut rows {
        row.sort_by(|a, b| a.bbox.x0.total_cmp(&b.bbox.x0));
    }
    rows
}

fn cluster_stream_fragments(
    page: &TextPage,
    fragments: &[TextFragment],
    kind: TableKind,
) -> Option<Table> {
    let rows = group_fragments_into_rows(fragments);
    let table_rows: Vec<&Vec<TextFragment>> = rows.iter().filter(|r| r.len() >= 2).collect();
    if table_rows.len() < 2 {
        return None;
    }

    // Cluster left edges into column tracks.
    let mut col_starts: Vec<f32> = table_rows
        .iter()
        .flat_map(|row| row.iter().map(|f| f.bbox.x0))
        .collect();
    dedup_coords(&mut col_starts, 12.0);
    if col_starts.len() < 2 {
        return None;
    }

    let max_x = table_rows
        .iter()
        .flat_map(|row| row.iter().map(|f| f.bbox.x1))
        .fold(f32::NEG_INFINITY, f32::max);
    let mut col_edges = Vec::with_capacity(col_starts.len() + 1);
    col_edges.push(col_starts[0]);
    for pair in col_starts.windows(2) {
        col_edges.push(pair[1] - 2.0);
    }
    col_edges.push(max_x + 2.0);

    let mut row_edges = Vec::with_capacity(table_rows.len() + 1);
    for (idx, row) in table_rows.iter().enumerate() {
        let y0 = row.iter().map(|f| f.bbox.y0).fold(f32::INFINITY, f32::min);
        let y1 = row
            .iter()
            .map(|f| f.bbox.y1)
            .fold(f32::NEG_INFINITY, f32::max);
        if idx == 0 {
            row_edges.push(y0);
        } else if let Some(prev) = row_edges.last_mut() {
            *prev = f32::midpoint(*prev, y0);
        }
        row_edges.push(y1);
    }

    let table = build_table_from_edges(page, col_edges, row_edges, kind);
    (table_nonempty_cells(&table, page) >= 4).then_some(table)
}

fn build_table_from_edges(
    page: &TextPage,
    column_edges: Vec<f32>,
    row_edges: Vec<f32>,
    kind: TableKind,
) -> Table {
    let rows = row_edges.len().saturating_sub(1);
    let cols = column_edges.len().saturating_sub(1);
    let mut cells = Vec::with_capacity(rows * cols);

    for r in 0..rows {
        let y0 = row_edges[r];
        let y1 = row_edges[r + 1];
        for c in 0..cols {
            let x0 = column_edges[c];
            let x1 = column_edges[c + 1];
            let cell_box = Rect::new(x0, y0, x1, y1);

            let mut matched_lines: Vec<u32> = Vec::new();
            for (line_idx, line) in page.lines().iter().enumerate() {
                // Match lines whose vertical center lies in the row and horizontal span overlaps
                // the cell (for lines spanning multiple cells, any char inside this cell counts).
                let lmid_y = f32::midpoint(line.bbox.y0, line.bbox.y1);
                if lmid_y >= y0 - 1.0 && lmid_y <= y1 + 1.0 {
                    let has_char_in_cell = page.line_chars(line).iter().any(|ch| {
                        if ch.c.is_whitespace() {
                            return false;
                        }
                        let cb = ch.quad.bounds();
                        let cx = f32::midpoint(cb.x0, cb.x1);
                        let cy = f32::midpoint(cb.y0, cb.y1);
                        cx >= x0 - 1.0 && cx <= x1 + 1.0 && cy >= y0 - 1.0 && cy <= y1 + 1.0
                    });
                    if has_char_in_cell {
                        matched_lines.push(line_idx as u32);
                    }
                }
            }

            let mut blocks = Vec::new();
            for run in contiguous_u32_runs(&matched_lines) {
                blocks.push(Block {
                    bbox: cell_box,
                    content: BlockContent::Text(TextBlock {
                        lines: run,
                        role: if r == 0 {
                            TextRole::Heading(3)
                        } else {
                            TextRole::Body
                        },
                    }),
                });
            }

            cells.push(Cell {
                row: r as u32,
                column: c as u32,
                row_span: 1,
                column_span: 1,
                bbox: cell_box,
                blocks,
            });
        }
    }

    Table {
        kind,
        column_edges,
        row_edges,
        header_rows: u32::from(rows > 1),
        cells,
    }
}

fn contiguous_u32_runs(indices: &[u32]) -> Vec<std::ops::Range<u32>> {
    let mut runs = Vec::new();
    let mut i = 0;
    while i < indices.len() {
        let start = indices[i];
        let mut end = start + 1;
        while i + 1 < indices.len() && indices[i + 1] == end {
            i += 1;
            end += 1;
        }
        runs.push(start..end);
        i += 1;
    }
    runs
}

fn dedup_coords(coords: &mut Vec<f32>, tol: f32) {
    coords.sort_by(f32::total_cmp);
    let mut merged: Vec<f32> = Vec::with_capacity(coords.len());
    for &c in coords.iter() {
        match merged.last_mut() {
            Some(last) if (c - *last).abs() <= tol => {
                *last = f32::midpoint(*last, c);
            }
            _ => merged.push(c),
        }
    }
    *coords = merged;
}

fn table_bbox(table: &Table) -> Rect {
    let x0 = table.column_edges.first().copied().unwrap_or(0.0);
    let x1 = table.column_edges.last().copied().unwrap_or(0.0);
    let y0 = table.row_edges.first().copied().unwrap_or(0.0);
    let y1 = table.row_edges.last().copied().unwrap_or(0.0);
    Rect::new(x0, y0, x1, y1)
}

fn already_covered(existing: &[ScoredTable], cand: &Table) -> bool {
    let cb = table_bbox(cand);
    existing.iter().any(|s| {
        let eb = table_bbox(&s.table);
        let inter = cb.intersect(eb);
        let ia = inter.width() * inter.height();
        let ca = (cb.width() * cb.height()).max(1.0);
        ia / ca > 0.5
    })
}

fn cell_has_text(cell: &Cell, page: &TextPage) -> bool {
    cell_text_bbox(cell, page).is_some()
}

fn cell_text_bbox(cell: &Cell, page: &TextPage) -> Option<Rect> {
    let mut area = Rect::INVALID;
    for block in &cell.blocks {
        if let BlockContent::Text(tb) = &block.content {
            for line in page.block_lines(tb) {
                for ch in page.line_chars(line) {
                    if ch.c.is_whitespace() {
                        continue;
                    }
                    let cb = ch.quad.bounds();
                    let mid_x = f32::midpoint(cb.x0, cb.x1);
                    let mid_y = f32::midpoint(cb.y0, cb.y1);
                    if cell
                        .bbox
                        .inset(-2.0, -2.0)
                        .contains(Point::new(mid_x, mid_y))
                    {
                        area = area.enclose(cb);
                    }
                }
            }
        }
    }
    area.is_valid().then_some(area)
}

fn table_nonempty_cells(table: &Table, page: &TextPage) -> usize {
    table
        .cells
        .iter()
        .filter(|cell| cell_has_text(cell, page))
        .count()
}

fn spread_metric(values: &[f32]) -> f32 {
    if values.len() < 2 {
        return 0.0;
    }
    let mean = values.iter().sum::<f32>() / values.len() as f32;
    let avg_dev = values.iter().map(|&v| (v - mean).abs()).sum::<f32>() / values.len() as f32;
    avg_dev
}

// =========================================================================
// E-43: Running Header / Footer Detection & Stripping
// =========================================================================

/// Threshold configuration for [`detect_running_headers_footers`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct RunningMarginConfig {
    /// Fraction of page height from the top edge searched for running headers (default `0.12`).
    pub header_band_fraction: f32,
    /// Fraction of page height from the bottom edge searched for running footers (default `0.12`).
    pub footer_band_fraction: f32,
    /// Minimum fraction of pages on which a normalized line must recur (default `0.5`).
    pub min_page_fraction: f32,
    /// Minimum total number of pages required before classifying running margins (default `2`).
    pub min_pages: usize,
}

impl Default for RunningMarginConfig {
    fn default() -> Self {
        Self {
            header_band_fraction: 0.12,
            footer_band_fraction: 0.12,
            min_page_fraction: 0.5,
            min_pages: 2,
        }
    }
}

/// Detected running header and footer templates and vertical cutoffs across a document.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RunningMargins {
    /// Normalized running header line templates (digits/page numbers replaced with `#`).
    pub header_lines: Vec<String>,
    /// Normalized running footer line templates (digits/page numbers replaced with `#`).
    pub footer_lines: Vec<String>,
    /// Lowest Y coordinate (`y1`) reached by any matched running header line.
    pub header_y_cutoff: f32,
    /// Highest Y coordinate (`y0`) reached by any matched running footer line.
    pub footer_y_cutoff: f32,
}

/// Detects recurring running headers and footers across `pages` under `config`.
///
/// Page numbers (Arabic digits and standalone Roman numerals) are normalized to `#` before
/// matching so lines such as `"Chapter 1  Page 3"` and `"Chapter 1  Page 4"` are recognized as
/// the same running margin.
#[must_use]
pub fn detect_running_headers_footers(
    pages: &[TextPage],
    config: &RunningMarginConfig,
) -> RunningMargins {
    if pages.len() < config.min_pages.max(2) {
        return RunningMargins::default();
    }

    let min_count = ((pages.len() as f32 * config.min_page_fraction).ceil() as usize).max(2);
    let mut header_counts: BTreeMap<String, (usize, f32)> = BTreeMap::new();
    let mut footer_counts: BTreeMap<String, (usize, f32)> = BTreeMap::new();

    for page in pages {
        let bounds = page.bounds();
        let h = bounds.height();
        if h <= 0.0 {
            continue;
        }
        let header_limit = bounds.y0 + h * config.header_band_fraction.clamp(0.0, 0.45);
        let footer_limit = bounds.y1 - h * config.footer_band_fraction.clamp(0.0, 0.45);

        let mut seen_header = BTreeSet::new();
        let mut seen_footer = BTreeSet::new();

        for line in page.lines() {
            let norm = normalize_margin_line(&page.line_text(line));
            if norm.is_empty() {
                continue;
            }
            if line.bbox.y1 <= header_limit && seen_header.insert(norm.clone()) {
                let entry = header_counts.entry(norm).or_insert((0, bounds.y0));
                entry.0 += 1;
                entry.1 = entry.1.max(line.bbox.y1);
            } else if line.bbox.y0 >= footer_limit && seen_footer.insert(norm.clone()) {
                let entry = footer_counts.entry(norm).or_insert((0, bounds.y1));
                entry.0 += 1;
                entry.1 = entry.1.min(line.bbox.y0);
            }
        }
    }

    let mut header_lines = Vec::new();
    let mut header_y_cutoff = 0.0_f32;
    for (sig, (count, max_y1)) in header_counts {
        if count >= min_count {
            header_lines.push(sig);
            header_y_cutoff = header_y_cutoff.max(max_y1);
        }
    }

    let mut footer_lines = Vec::new();
    let mut footer_y_cutoff = f32::INFINITY;
    for (sig, (count, min_y0)) in footer_counts {
        if count >= min_count {
            footer_lines.push(sig);
            footer_y_cutoff = footer_y_cutoff.min(min_y0);
        }
    }
    if !footer_y_cutoff.is_finite() {
        footer_y_cutoff = 0.0;
    }

    RunningMargins {
        header_lines,
        footer_lines,
        header_y_cutoff,
        footer_y_cutoff,
    }
}

/// Returns a new [`TextPage`] with every line matching `margins` (or explicitly tagged as
/// [`TextRole::Header`] / [`TextRole::Footer`]) removed and all character, line, and block
/// indices cleanly re-indexed.
#[must_use]
pub fn strip_running_headers_footers(page: &TextPage, margins: &RunningMargins) -> TextPage {
    let header_set: BTreeSet<&str> = margins.header_lines.iter().map(String::as_str).collect();
    let footer_set: BTreeSet<&str> = margins.footer_lines.iter().map(String::as_str).collect();

    // Mark lines belonging to explicit Header/Footer blocks as well.
    let mut role_dropped: Vec<bool> = vec![false; page.lines.len()];
    for block in page.all_blocks() {
        if let BlockContent::Text(tb) = &block.content
            && matches!(tb.role, TextRole::Header | TextRole::Footer)
        {
            for idx in (tb.lines.start as usize)..(tb.lines.end as usize).min(role_dropped.len()) {
                role_dropped[idx] = true;
            }
        }
    }

    let mut keep_line = vec![true; page.lines.len()];
    for (idx, line) in page.lines.iter().enumerate() {
        if role_dropped[idx] {
            keep_line[idx] = false;
            continue;
        }
        let norm = normalize_margin_line(&page.line_text(line));
        let is_header = !header_set.is_empty()
            && line.bbox.y1 <= margins.header_y_cutoff + 2.0
            && header_set.contains(norm.as_str());
        let is_footer = !footer_set.is_empty()
            && margins.footer_y_cutoff > 0.0
            && line.bbox.y0 >= margins.footer_y_cutoff - 2.0
            && footer_set.contains(norm.as_str());
        if is_header || is_footer {
            keep_line[idx] = false;
        }
    }

    // Compact chars and lines while recording old_line_idx -> new_line_idx.
    let mut new_chars: Vec<TextChar> = Vec::with_capacity(page.chars.len());
    let mut new_lines: Vec<Line> = Vec::with_capacity(page.lines.len());
    let mut line_remap: Vec<Option<u32>> = vec![None; page.lines.len()];

    for (old_idx, line) in page.lines.iter().enumerate() {
        if !keep_line[old_idx] {
            continue;
        }
        let new_char_start = new_chars.len() as u32;
        new_chars.extend_from_slice(page.line_chars(line));
        let new_char_end = new_chars.len() as u32;
        let new_idx = new_lines.len() as u32;
        line_remap[old_idx] = Some(new_idx);
        let mut cloned = line.clone();
        cloned.chars = new_char_start..new_char_end;
        new_lines.push(cloned);
    }

    let new_blocks = remap_blocks(&page.blocks, &line_remap, &new_lines);

    TextPage {
        bounds: page.bounds,
        blocks: new_blocks,
        lines: new_lines,
        chars: new_chars,
        fonts: page.fonts.clone(),
        languages: page.languages.clone(),
        structure: page.structure.clone(),
        metatext: page.metatext.clone(),
        warnings: page.warnings.clone(),
        stencil_colors: page.stencil_colors.clone(),
    }
}

fn remap_blocks(blocks: &[Block], line_remap: &[Option<u32>], new_lines: &[Line]) -> Vec<Block> {
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        match &block.content {
            BlockContent::Text(tb) => {
                let mut kept: Vec<u32> = Vec::new();
                for old in (tb.lines.start as usize)..(tb.lines.end as usize) {
                    if let Some(Some(new_idx)) = line_remap.get(old) {
                        kept.push(*new_idx);
                    }
                }
                for run in contiguous_u32_runs(&kept) {
                    let bbox = new_lines
                        .get(run.start as usize..run.end as usize)
                        .unwrap_or_default()
                        .iter()
                        .fold(Rect::INVALID, |acc, l| acc.enclose(l.bbox));
                    out.push(Block {
                        bbox: if bbox.is_valid() { bbox } else { block.bbox },
                        content: BlockContent::Text(TextBlock {
                            lines: run,
                            role: tb.role,
                        }),
                    });
                }
            }
            BlockContent::Structure(sb) => {
                let children = remap_blocks(&sb.children, line_remap, new_lines);
                if !children.is_empty() {
                    let bbox = children
                        .iter()
                        .fold(Rect::INVALID, |acc, b| acc.enclose(b.bbox));
                    out.push(Block {
                        bbox: if bbox.is_valid() { bbox } else { block.bbox },
                        content: BlockContent::Structure(StructureBlock {
                            role: sb.role,
                            name: sb.name.clone(),
                            index: sb.index,
                            id: sb.id,
                            children,
                        }),
                    });
                }
            }
            BlockContent::Grid(table) => {
                let mut new_table = table.clone();
                for cell in &mut new_table.cells {
                    cell.blocks = remap_blocks(&cell.blocks, line_remap, new_lines);
                }
                out.push(Block {
                    bbox: block.bbox,
                    content: BlockContent::Grid(new_table),
                });
            }
            BlockContent::Image(_) | BlockContent::Vector(_) => out.push(block.clone()),
        }
    }
    out
}

fn normalize_margin_line(text: &str) -> String {
    let mut tokens = Vec::new();
    for tok in text.split_whitespace() {
        let stripped =
            tok.trim_matches(|c: char| matches!(c, '-' | '|' | '.' | '(' | ')' | '[' | ']'));
        if !stripped.is_empty()
            && (stripped.chars().all(|c| c.is_ascii_digit()) || is_roman_numeral(stripped))
        {
            tokens.push("#".to_owned());
        } else {
            tokens.push(tok.to_ascii_lowercase());
        }
    }
    tokens.join(" ")
}

fn is_roman_numeral(s: &str) -> bool {
    let len = s.len();
    (1..=6).contains(&len)
        && s.bytes().all(|b| {
            matches!(
                b,
                b'i' | b'v' | b'x' | b'l' | b'c' | b'I' | b'V' | b'X' | b'L' | b'C'
            )
        })
}

// =========================================================================
// E-40: Structure-Tree Attached MathML Extraction
// =========================================================================

/// A mathematical formula extracted from a PDF structure tree (`Formula` element) together with
/// any attached `MathML` and `LaTeX` fallback representation.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractedFormula {
    /// Zero-based page index provided by the caller.
    pub page: usize,
    /// Bounding rectangle of the formula in page space.
    pub bbox: Rect,
    /// Attached or synthesized Presentation `MathML` markup (`<math>...</math>`).
    pub mathml: Option<String>,
    /// `LaTeX` or plain-text `/ActualText` fallback representation.
    pub latex_fallback: Option<String>,
}

/// Extracts all structure-tagged mathematical formulas (`Formula`) from `page`.
///
/// Inspects both nested [`StructureBlock`] trees (when `StextOptions::structured` is enabled) and
/// character-level [`TextChar::structure`] ancestry, picking up attached `MathML` or `LaTeX`
/// `/ActualText` / `/Alt` descriptions from [`TextPage::metatext`] and synthesizing Presentation
/// `MathML` and `LaTeX` fallbacks from styled glyphs when absent.
#[must_use]
pub fn extract_mathml_from_page(page: &TextPage, page_index: usize) -> Vec<ExtractedFormula> {
    let mut formulas: Vec<ExtractedFormula> = Vec::new();

    // 1. Collect formulas from explicit StructureBlock nodes.
    for block in page.all_blocks() {
        if let BlockContent::Structure(sb) = &block.content
            && is_formula_role(sb.role, &sb.name)
        {
            let chars = collect_block_chars(block, page);
            let bbox = if block.bbox.is_valid() {
                block.bbox
            } else {
                chars_bbox(&chars)
            };
            if bbox.is_valid() {
                formulas.push(build_formula(page, page_index, bbox, &chars));
            }
        }
    }

    // 2. Collect formulas from character-level structure ancestry (covers non-structured runs).
    let mut by_formula_node: BTreeMap<u32, Vec<TextChar>> = BTreeMap::new();
    for &ch in page.chars() {
        if let Some(sid) = ch.structure
            && let Some(formula_root) = find_formula_ancestor(page, sid)
        {
            by_formula_node
                .entry(formula_root.0.get())
                .or_default()
                .push(ch);
        }
    }

    for chars in by_formula_node.into_values() {
        let bbox = chars_bbox(&chars);
        if !bbox.is_valid() {
            continue;
        }
        let already = formulas.iter().any(|existing| {
            let inter = existing.bbox.intersect(bbox);
            inter.width() * inter.height() > 0.0 || existing.bbox == bbox
        });
        if !already {
            formulas.push(build_formula(page, page_index, bbox, &chars));
        }
    }

    // 3. Also pick up standalone metatext carrying embedded `<math` markup not already matched.
    for meta in page.metatext() {
        if meta.text.contains("<math") && meta.bbox.is_valid() {
            let already = formulas.iter().any(|f| touches(f.bbox, meta.bbox));
            if !already {
                formulas.push(ExtractedFormula {
                    page: page_index,
                    bbox: meta.bbox,
                    mathml: Some(meta.text.to_string()),
                    latex_fallback: None,
                });
            }
        }
    }

    formulas.sort_by(|a, b| {
        a.bbox
            .y0
            .total_cmp(&b.bbox.y0)
            .then_with(|| a.bbox.x0.total_cmp(&b.bbox.x0))
    });
    formulas
}

fn is_formula_role(role: Option<StructureRole>, name: &str) -> bool {
    role == Some(StructureRole::Formula)
        || name.eq_ignore_ascii_case("Formula")
        || name.eq_ignore_ascii_case("Math")
}

fn find_formula_ancestor(page: &TextPage, start: StructureId) -> Option<StructureId> {
    let mut current = Some(start);
    for _ in 0..64 {
        let sid = current?;
        let elem = page.structure(sid)?;
        if is_formula_role(elem.role, &elem.name) {
            return Some(sid);
        }
        current = elem.parent;
    }
    None
}

fn collect_block_chars(block: &Block, page: &TextPage) -> Vec<TextChar> {
    let mut out = Vec::new();
    match &block.content {
        BlockContent::Text(tb) => {
            for line in page.block_lines(tb) {
                out.extend_from_slice(page.line_chars(line));
            }
        }
        BlockContent::Structure(sb) => {
            for child in &sb.children {
                out.extend(collect_block_chars(child, page));
            }
        }
        BlockContent::Grid(table) => {
            for cell in &table.cells {
                for child in &cell.blocks {
                    out.extend(collect_block_chars(child, page));
                }
            }
        }
        BlockContent::Image(_) | BlockContent::Vector(_) => {}
    }
    out
}

fn chars_bbox(chars: &[TextChar]) -> Rect {
    chars
        .iter()
        .fold(Rect::INVALID, |acc, ch| acc.enclose(ch.quad.bounds()))
}

fn build_formula(
    page: &TextPage,
    page_index: usize,
    bbox: Rect,
    chars: &[TextChar],
) -> ExtractedFormula {
    let mut mathml: Option<String> = None;
    let mut latex_fallback: Option<String> = None;

    for meta in page.metatext() {
        if !meta.bbox.is_valid() || !touches(meta.bbox, bbox.inset(-2.0, -2.0)) {
            continue;
        }
        let text = meta.text.trim();
        if text.is_empty() {
            continue;
        }
        if text.contains("<math") {
            mathml = Some(text.to_owned());
        } else if matches!(
            meta.kind,
            MetatextKind::ActualText | MetatextKind::Alternate | MetatextKind::Expansion
        ) && latex_fallback.is_none()
        {
            latex_fallback = Some(text.to_owned());
        }
    }

    if mathml.is_none() && !chars.is_empty() {
        mathml = Some(synthesize_presentation_mathml(chars));
    }
    if latex_fallback.is_none() && !chars.is_empty() {
        latex_fallback = Some(synthesize_latex(chars));
    }

    ExtractedFormula {
        page: page_index,
        bbox,
        mathml,
        latex_fallback,
    }
}

fn synthesize_presentation_mathml(chars: &[TextChar]) -> String {
    let mut out = String::from("<math xmlns=\"http://www.w3.org/1998/Math/MathML\"><mrow>");
    let mut i = 0_usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch.c.is_whitespace() {
            i += 1;
            continue;
        }
        // Check if followed by superscript or subscript run.
        let base_elem = mathml_atom(ch.c);
        if i + 1 < chars.len()
            && (chars[i + 1].style.contains(Style::SUPERSCRIPT)
                || chars[i + 1].style.contains(Style::SUBSCRIPT))
        {
            let is_sup = chars[i + 1].style.contains(Style::SUPERSCRIPT);
            let flag = if is_sup {
                Style::SUPERSCRIPT
            } else {
                Style::SUBSCRIPT
            };
            let mut j = i + 1;
            let mut script_body = String::new();
            while j < chars.len() && chars[j].style.contains(flag) {
                if !chars[j].c.is_whitespace() {
                    script_body.push_str(&mathml_atom(chars[j].c));
                }
                j += 1;
            }
            let tag = if is_sup { "msup" } else { "msub" };
            out.push('<');
            out.push_str(tag);
            out.push('>');
            out.push_str(&base_elem);
            out.push_str("<mrow>");
            out.push_str(&script_body);
            out.push_str("</mrow></");
            out.push_str(tag);
            out.push('>');
            i = j;
        } else {
            out.push_str(&base_elem);
            i += 1;
        }
    }
    out.push_str("</mrow></math>");
    out
}

fn mathml_atom(c: char) -> String {
    let escaped = match c {
        '<' => "&lt;".to_owned(),
        '>' => "&gt;".to_owned(),
        '&' => "&amp;".to_owned(),
        other => other.to_string(),
    };
    if c.is_ascii_digit() {
        format!("<mn>{escaped}</mn>")
    } else if c.is_alphabetic() {
        format!("<mi>{escaped}</mi>")
    } else {
        format!("<mo>{escaped}</mo>")
    }
}

fn synthesize_latex(chars: &[TextChar]) -> String {
    let mut out = String::new();
    let mut i = 0_usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch.style.contains(Style::SUPERSCRIPT) {
            out.push_str("^{");
            while i < chars.len() && chars[i].style.contains(Style::SUPERSCRIPT) {
                out.push(chars[i].c);
                i += 1;
            }
            out.push('}');
        } else if ch.style.contains(Style::SUBSCRIPT) {
            out.push_str("_{");
            while i < chars.len() && chars[i].style.contains(Style::SUBSCRIPT) {
                out.push(chars[i].c);
                i += 1;
            }
            out.push('}');
        } else {
            out.push(ch.c);
            i += 1;
        }
    }
    out.trim().to_owned()
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<TableStrategy>();
    assert_shared::<TableQualityScore>();
    assert_shared::<ScoredTable>();
    assert_shared::<RunningMarginConfig>();
    assert_shared::<RunningMargins>();
    assert_shared::<ExtractedFormula>();
};

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::sync::Arc;

    use rupdf_core::{ColorRgba8, Quad};
    use rupdf_font::WritingMode;

    use super::*;
    use crate::{FontId, Metatext, StructureElement, VectorBlock};

    fn add_line(
        page: &mut TextPage,
        text: &str,
        x0: f32,
        y: f32,
        size: f32,
        style: Style,
        structure: Option<StructureId>,
    ) -> u32 {
        let start = page.chars.len() as u32;
        let mut x = x0;
        let mut bbox = Rect::INVALID;
        for c in text.chars() {
            let quad = Quad {
                ul: Point::new(x, y - size * 0.8),
                ur: Point::new(x + size * 0.55, y - size * 0.8),
                ll: Point::new(x, y + size * 0.2),
                lr: Point::new(x + size * 0.55, y + size * 0.2),
            };
            bbox = bbox.enclose(quad.bounds());
            page.chars.push(TextChar {
                c,
                origin: Point::new(x, y),
                quad,
                size,
                color: ColorRgba8::BLACK,
                style,
                bidi_level: 0,
                font: FontId(0),
                language: None,
                structure,
            });
            x += size * 0.55;
        }
        let end = page.chars.len() as u32;
        let idx = page.lines.len() as u32;
        page.lines.push(Line {
            chars: start..end,
            bbox,
            direction: Point::new(1.0, 0.0),
            writing_mode: WritingMode::Horizontal,
            size,
            starts_block: true,
            is_joined: false,
        });
        page.blocks.push(Block {
            bbox,
            content: BlockContent::Text(TextBlock {
                lines: idx..idx + 1,
                role: TextRole::Body,
            }),
        });
        idx
    }

    #[test]
    fn multi_strategy_table_detection_and_scoring() {
        let mut page = TextPage {
            bounds: Rect::new(0.0, 0.0, 400.0, 300.0),
            ..TextPage::default()
        };
        // 3x2 ruled + aligned table: cols at x=20..120, 120..220; rows at y=20..40, 40..60, 60..80.
        for &y in &[20.0, 40.0, 60.0, 80.0] {
            page.blocks.push(Block {
                bbox: Rect::new(20.0, y, 220.0, y + 1.0),
                content: BlockContent::Vector(VectorBlock {
                    is_stroked: true,
                    is_rectangle: false,
                    color: ColorRgba8::BLACK,
                }),
            });
        }
        for &x in &[20.0, 120.0, 220.0] {
            page.blocks.push(Block {
                bbox: Rect::new(x, 20.0, x + 1.0, 80.0),
                content: BlockContent::Vector(VectorBlock {
                    is_stroked: true,
                    is_rectangle: false,
                    color: ColorRgba8::BLACK,
                }),
            });
        }
        add_line(&mut page, "Item", 28.0, 34.0, 10.0, Style::BOLD, None);
        add_line(&mut page, "Price", 128.0, 34.0, 10.0, Style::BOLD, None);
        add_line(&mut page, "Apple", 28.0, 54.0, 10.0, Style::default(), None);
        add_line(&mut page, "1.50", 128.0, 54.0, 10.0, Style::default(), None);
        add_line(&mut page, "Pear", 28.0, 74.0, 10.0, Style::default(), None);
        add_line(&mut page, "2.00", 128.0, 74.0, 10.0, Style::default(), None);

        let auto = detect_tables_with_strategy(&page, TableStrategy::Auto);
        assert!(!auto.is_empty(), "auto should find table");
        let best = &auto[0];
        assert_eq!(best.strategy, TableStrategy::Lattice);
        assert!(best.score.overall >= 0.7 && best.score.overall <= 1.0);
        assert!(best.score.completeness >= 0.99);
        assert!(best.score.ruling_support >= 0.85);
        assert!(best.score.alignment >= 0.9);
    }

    #[test]
    fn running_headers_and_footers_are_detected_and_stripped() {
        let mut pages = Vec::new();
        for p in 1..=3 {
            let mut page = TextPage {
                bounds: Rect::new(0.0, 0.0, 400.0, 500.0),
                ..TextPage::default()
            };
            add_line(
                &mut page,
                "Annual Report 2026",
                40.0,
                25.0,
                10.0,
                Style::default(),
                None,
            );
            add_line(
                &mut page,
                &format!("Unique body paragraph on page {p}"),
                40.0,
                200.0,
                12.0,
                Style::default(),
                None,
            );
            add_line(
                &mut page,
                &format!("Page {p} of 3"),
                160.0,
                480.0,
                9.0,
                Style::default(),
                None,
            );
            pages.push(page);
        }

        let margins = detect_running_headers_footers(&pages, &RunningMarginConfig::default());
        assert!(
            margins
                .header_lines
                .iter()
                .any(|h| h.contains("annual report"))
        );
        assert!(margins.footer_lines.iter().any(|f| f == "page # of #"));

        let stripped = strip_running_headers_footers(&pages[1], &margins);
        let texts: Vec<String> = stripped
            .lines()
            .iter()
            .map(|l| stripped.line_text(l))
            .collect();
        assert_eq!(texts, vec!["Unique body paragraph on page 2"]);
    }

    #[test]
    fn extracts_attached_and_synthesized_mathml_formulas() {
        let mut page = TextPage {
            bounds: Rect::new(0.0, 0.0, 400.0, 300.0),
            ..TextPage::default()
        };
        let sid = StructureId(NonZeroU32::new(1).expect("nonzero"));
        page.structure.push(StructureElement {
            parent: None,
            role: Some(StructureRole::Formula),
            name: Arc::from("Formula"),
            index: 0,
        });
        add_line(
            &mut page,
            "E=mc",
            40.0,
            100.0,
            12.0,
            Style::default(),
            Some(sid),
        );
        add_line(
            &mut page,
            "2",
            68.0,
            96.0,
            8.0,
            Style::SUPERSCRIPT,
            Some(sid),
        );
        page.metatext.push(Metatext {
            kind: MetatextKind::ActualText,
            text: Arc::from("E = mc^2"),
            bbox: Rect::new(38.0, 86.0, 80.0, 106.0),
        });

        let formulas = extract_mathml_from_page(&page, 0);
        assert_eq!(formulas.len(), 1);
        assert_eq!(formulas[0].latex_fallback.as_deref(), Some("E = mc^2"));
        let mml = formulas[0].mathml.as_deref().expect("synthesized mathml");
        assert!(mml.contains("<math"));
        assert!(mml.contains("<msup>"));
    }
}
