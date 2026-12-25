//! Finds tables, with or without drawn lines.

use std::collections::BTreeMap;

use rupdf_core::{CancelToken, Cancelled, Rect};

use crate::cover::{Cover, Span};
use crate::frame::{shared, touches};
use crate::lines::part_of;
use crate::raw::{RawBlock, RawCell, RawChar, RawContent, RawLine, RawTable, Rule};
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

/// Finds the tables among the lines of a page.
pub(crate) fn find(
    lines: Vec<RawLine>,
    rules: &[Rule],
    options: &StextOptions,
    cancel: &CancelToken,
) -> Result<Found, Cancelled> {
    let tuning = &options.tuning;
    let (mut level, mut rest): (Vec<RawLine>, Vec<RawLine>) =
        lines.into_iter().partition(RawLine::is_level);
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
    rest.extend(others);
    Ok(Found { tables, rest })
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
