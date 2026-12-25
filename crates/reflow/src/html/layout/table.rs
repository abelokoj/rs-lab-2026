//! Tables: columns, rows, and collapsed borders.

use std::sync::{Arc, OnceLock};

use super::{
    Flow, Fragment, FragmentKind, Gap, Layouter, Placed, SLACK, Space, adopt, avoids_breaks,
    clamp_height, definite_height, margin, padding,
};
use crate::html::boxes::{BoxId, GroupKind, LayoutBox, Row, RowGroup, Table};
use crate::html::css::{
    BorderCollapse, BorderStyle, Break, CaptionSide, CssColor, Display, Length, Rgba, Sides, Size,
    Style, TableLayout, VerticalAlign,
};

/// Most columns of a table. Cells past them go to the last one.
const MAX_COLUMNS: usize = 5000;

/// Largest grid whose borders are collapsed; larger ones only lose the space between cells.
const MAX_COLLAPSED: usize = 2_000_000;

/// What a table has besides its cells. Positions are relative to the border box.
#[derive(Debug, Default)]
pub(in crate::html) struct TableParts {
    /// Backgrounds of columns, row groups, and rows, from back to front.
    pub(in crate::html) bands: Vec<Placed>,
    pub(in crate::html) rows: Vec<RowPart>,
    /// Bottom of the header rows, which every page repeats.
    pub(in crate::html) header: Option<f32>,
    pub(in crate::html) borders: Vec<BorderLine>,
}

#[derive(Debug, Clone, Copy)]
pub(in crate::html) struct RowPart {
    pub(in crate::html) top: f32,
    pub(in crate::html) bottom: f32,
    /// What a page break above the row means.
    pub(in crate::html) gap: Gap,
    pub(in crate::html) avoids_breaks: bool,
}

/// A collapsed border between cells, centered on the line from the first point to the second.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(in crate::html) struct BorderLine {
    pub(in crate::html) from: (f32, f32),
    pub(in crate::html) to: (f32, f32),
    pub(in crate::html) width: f32,
    pub(in crate::html) style: BorderStyle,
    pub(in crate::html) color: Rgba,
}

/// A cell with its place in the grid.
#[derive(Debug, Clone, Copy)]
struct GridCell {
    content: BoxId,
    row: usize,
    column: usize,
    rows: usize,
    columns: usize,
}

struct Grid<'t> {
    cells: Vec<GridCell>,
    /// Rows with the index of their group, header first and footer last.
    rows: Vec<(usize, &'t Row)>,
    groups: Vec<&'t RowGroup>,
    columns: usize,
    /// Space between columns and between rows.
    gaps: (f32, f32),
    borders: Option<Borders>,
}

/// The collapsed borders of a table.
struct Borders {
    /// For each row the borders left of each column, and one right of the last.
    vertical: Vec<Option<Edge>>,
    /// For each line between rows the borders of each column.
    horizontal: Vec<Option<Edge>>,
    /// The part of the outer borders that lies inside the table.
    outer: Sides<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Edge {
    width: f32,
    style: BorderStyle,
    color: Rgba,
}

/// Widths that the content of a column asks for.
#[derive(Debug, Clone, Copy, Default)]
struct Column {
    least: f32,
    most: f32,
    percent: Option<f32>,
    is_fixed: bool,
}

impl<'l> Layouter<'l> {
    /// Returns the intrinsic widths of the border box of a table.
    pub(super) fn table_widths(&mut self, item: &'l LayoutBox, table: &'l Table) -> (f32, f32) {
        let grid = self.grid(item, table);
        let columns = self.columns_of(&grid, table);
        let around =
            self.table_edges(item, &grid, 0.0).width() + grid.gaps.0 * (grid.columns + 1) as f32;
        let least: f32 = columns.iter().map(|column| column.least).sum();
        let percent: f32 = columns.iter().filter_map(|column| column.percent).sum();
        let rest: f32 = columns
            .iter()
            .filter(|column| column.percent.is_none())
            .map(|column| column.most)
            .sum();
        let mut most: f32 = columns.iter().map(|column| column.most).sum();
        // The table is so wide that each share is enough.
        for column in &columns {
            if let Some(percent) = column.percent.filter(|percent| *percent > 0.0) {
                most = most.max(column.most / percent);
            }
        }
        if percent < 0.99 {
            most = most.max(rest / (1.0 - percent));
        }
        let mut widths = (least + around, most.max(least) + around);
        for &caption in &table.captions {
            let least = self.outer_intrinsic(caption).0;
            widths = (widths.0.max(least), widths.1.max(least));
        }
        widths
    }

    /// Lays out a table with its captions.
    pub(super) fn table(
        &mut self,
        item: &'l LayoutBox,
        table: &'l Table,
        width: f32,
        forced_height: Option<f32>,
        space: Space,
    ) -> Fragment {
        if self.is_stopped() {
            return empty(item, width);
        }
        if table.captions.is_empty() {
            return self.table_box(item, table, width, forced_height, space);
        }
        let tree = self.tree;
        let is_above = |id: &&BoxId| tree.get(**id).style.caption_side == CaptionSide::Top;
        let above = table.captions.iter().filter(is_above).copied().map(Some);
        let below = table.captions.iter().filter(|id| !is_above(id));
        let parts = above.chain([None]).chain(below.copied().map(Some));
        let mut flow = Flow::default();
        let mut baseline = None;
        for part in parts {
            let gap = if flow.children.is_empty() {
                Gap::None
            } else {
                Gap::Avoid
            };
            let own_space = Space {
                offset: space.offset + flow.height,
                ..space
            };
            let (own, fragment) = match part {
                Some(id) => {
                    let own = tree
                        .get(id)
                        .style
                        .margin
                        .map(|side| margin(side, width).unwrap_or(0.0));
                    let own_width = (width - own.width()).max(0.0);
                    let own_space = Space { width, ..own_space };
                    (own, self.independent(id, own_width, None, own_space))
                }
                None => {
                    let rest = forced_height.map(|height| (height - flow.height).max(0.0));
                    let fragment = self.table_box(item, table, width, rest, own_space);
                    baseline = fragment.first_baseline.map(|first| first + flow.height);
                    (Sides::default(), Arc::new(fragment))
                }
            };
            let y = flow.height + own.top;
            flow.height = y + fragment.height + own.bottom;
            flow.push(Placed {
                x: own.left,
                y,
                fragment,
                gap,
            });
        }
        adopt(&mut flow);
        Fragment {
            style: item.style.anonymous(Display::Block),
            node: None,
            width,
            height: flow.height,
            border: Sides::default(),
            padding: Sides::default(),
            first_baseline: baseline,
            last_baseline: baseline,
            kind: FragmentKind::Flow,
            children: flow.children,
            pending: flow.pending,
            extent: OnceLock::new(),
        }
    }

    /// Lays out the grid of a table.
    fn table_box(
        &mut self,
        item: &'l LayoutBox,
        table: &'l Table,
        width: f32,
        forced_height: Option<f32>,
        space: Space,
    ) -> Fragment {
        let style = &item.style;
        let grid = self.grid(item, table);
        let edges = self.table_edges(item, &grid, space.width);
        let gaps = grid.gaps;
        let columns = self.columns_of(&grid, table);
        let room = width - edges.width() - gaps.0 * (grid.columns + 1) as f32;
        let widths = if style.table_layout == TableLayout::Fixed && style.width != Size::Auto {
            self.fixed_widths(&grid, table, room)
        } else {
            share(&columns, room)
        };
        // Left edge of each column, and the end of the last one.
        let mut lefts = Vec::with_capacity(grid.columns + 1);
        let mut x = edges.left + gaps.0;
        for width in &widths {
            lefts.push(x);
            x += width + gaps.0;
        }
        lefts.push(x);
        let span_width = |cell: &GridCell| {
            let own: f32 = widths[cell.column..cell.column + cell.columns].iter().sum();
            own + gaps.0 * (cell.columns - 1) as f32
        };

        // Lay out the cells, and find the baseline and the height of each row.
        let mut fragments = Vec::with_capacity(grid.cells.len());
        let mut heights: Vec<f32> = grid
            .rows
            .iter()
            .map(|(_, row)| row.style.height.resolve(None).unwrap_or(0.0))
            .collect();
        let mut baselines = vec![0.0_f32; grid.rows.len()];
        for cell in &grid.cells {
            if self.is_stopped() {
                break;
            }
            let own = Space {
                width: width - edges.width(),
                height: None,
                offset: space.offset,
            };
            let (fragment, _) = self.layout(cell.content, span_width(cell), None, own, None);
            if is_on_baseline(&fragment.style)
                && let Some(baseline) = fragment.first_baseline
            {
                baselines[cell.row] = baselines[cell.row].max(baseline);
            }
            fragments.push(fragment);
        }
        let needed = |cell: &GridCell, fragment: &Fragment| {
            let below = fragment
                .first_baseline
                .filter(|_| is_on_baseline(&fragment.style));
            let shift = below.map_or(0.0, |baseline| baselines[cell.row] - baseline);
            fragment.height + shift
        };
        for (cell, fragment) in grid.cells.iter().zip(&fragments) {
            if cell.rows == 1 {
                heights[cell.row] = heights[cell.row].max(needed(cell, fragment));
            }
        }
        for (cell, fragment) in grid.cells.iter().zip(&fragments) {
            if cell.rows > 1 {
                let rows = &mut heights[cell.row..cell.row + cell.rows];
                let have: f32 = rows.iter().sum::<f32>() + gaps.1 * (cell.rows - 1) as f32;
                if let Some(last) = rows.last_mut() {
                    *last += (needed(cell, fragment) - have).max(0.0);
                }
            }
        }
        let count = heights.len() as f32;
        let fixed = edges.height() + gaps.1 * (count + 1.0);
        let natural: f32 = heights.iter().sum::<f32>();
        let wanted = forced_height.unwrap_or_else(|| {
            let definite = definite_height(style, &edges, space.height);
            clamp_height(definite.unwrap_or(0.0), style, &edges, space.height)
        });
        let extra = wanted - fixed - natural;
        if extra > SLACK && !heights.is_empty() {
            for height in &mut heights {
                *height += if natural > 0.0 {
                    extra * *height / natural
                } else {
                    extra / count
                };
            }
        }

        let mut parts = TableParts::default();
        let mut y = edges.top + gaps.1;
        for (index, height) in heights.iter().enumerate() {
            parts.rows.push(RowPart {
                top: y,
                bottom: y + height,
                gap: self.row_gap(&grid, index, y),
                avoids_breaks: avoids_breaks(&grid.rows[index].1.style),
            });
            y += height + gaps.1;
        }
        let height = (y + edges.bottom).max(wanted);
        let header_rows = grid
            .rows
            .iter()
            .take_while(|(group, _)| grid.groups[*group].kind == GroupKind::Head)
            .count();
        if header_rows > 0 && header_rows < parts.rows.len() {
            parts.header = parts.rows.get(header_rows - 1).map(|row| row.bottom);
        }
        let is_mirrored = style.is_right_to_left();
        let mirror = |x: f32, own: f32| if is_mirrored { width - x - own } else { x };
        self.bands(&grid, table, &lefts, gaps.0, &mirror, &mut parts);
        if let Some(borders) = &grid.borders {
            parts.borders = border_lines(borders, &grid, &lefts, &parts.rows, &mirror);
        }

        let mut flow = Flow::default();
        for (cell, mut fragment) in grid.cells.iter().zip(fragments) {
            let last = cell.row + cell.rows - 1;
            let (top, bottom) = (parts.rows[cell.row].top, parts.rows[last].bottom);
            let free = bottom - top - fragment.height;
            let shift = match fragment.style.vertical_align {
                VerticalAlign::Top => 0.0,
                VerticalAlign::Middle => free / 2.0,
                VerticalAlign::Bottom => free,
                _ => fragment
                    .first_baseline
                    .map_or(0.0, |baseline| baselines[cell.row] - baseline),
            };
            fragment.height = bottom - top;
            for child in &mut fragment.children {
                child.y += shift;
                if let Gap::Forced { next, .. } = &mut child.gap {
                    *next += shift;
                }
            }
            for pending in &mut fragment.pending {
                pending.y += shift;
            }
            let move_down = |baseline: Option<f32>| baseline.map(|baseline| baseline + shift);
            fragment.first_baseline = move_down(fragment.first_baseline);
            fragment.last_baseline = move_down(fragment.last_baseline);
            let own_width = fragment.width;
            flow.children.push(Placed {
                x: mirror(lefts[cell.column], own_width),
                y: top,
                fragment: Arc::new(fragment),
                gap: Gap::None,
            });
        }
        adopt(&mut flow);
        // The baseline of a table is that of its first row.
        let first = flow
            .children
            .first()
            .map(|cell| cell.y + cell.fragment.first_baseline.unwrap_or(cell.fragment.height));
        Fragment {
            style: Arc::clone(style),
            node: item.node,
            width,
            height,
            border: if grid.borders.is_some() {
                edges
            } else {
                style.border_width
            },
            padding: if grid.borders.is_some() {
                Sides::default()
            } else {
                padding(style, space.width)
            },
            first_baseline: first,
            last_baseline: first,
            kind: FragmentKind::Table(parts),
            children: flow.children,
            pending: flow.pending,
            extent: OnceLock::new(),
        }
    }

    /// Returns the border and padding of a table.
    fn table_edges(&self, item: &LayoutBox, grid: &Grid<'_>, width: f32) -> Sides<f32> {
        match &grid.borders {
            Some(borders) => borders.outer,
            None => item.style.border_width.plus(&padding(&item.style, width)),
        }
    }

    /// Finds the place of each cell.
    fn grid(&mut self, item: &LayoutBox, table: &'l Table) -> Grid<'l> {
        let mut groups: Vec<&RowGroup> = table.groups.iter().collect();
        groups.sort_by_key(|group| match group.kind {
            GroupKind::Head => 0,
            GroupKind::Body => 1,
            GroupKind::Foot => 2,
        });
        let mut rows = Vec::new();
        let mut cells = Vec::new();
        let declared: usize = table.columns.iter().map(|column| column.span).sum();
        let mut columns = declared.min(MAX_COLUMNS);
        for (index, group) in groups.iter().enumerate() {
            // For each column the number of rows that a cell above still covers.
            let mut covered: Vec<usize> = Vec::new();
            for (number, row) in group.rows.iter().enumerate() {
                let mut column = 0;
                for cell in &row.cells {
                    while covered.get(column).is_some_and(|rows| *rows > 0) {
                        column += 1;
                    }
                    let left = group.rows.len() - number;
                    let height = if cell.row_span == 0 {
                        left
                    } else {
                        cell.row_span.min(left)
                    };
                    let start = column.min(MAX_COLUMNS - 1);
                    let span = cell.column_span.clamp(1, MAX_COLUMNS - start);
                    let end = start + span;
                    if covered.len() < end {
                        covered.resize(end, 0);
                    }
                    for rows in &mut covered[start..end] {
                        *rows = height;
                    }
                    cells.push(GridCell {
                        content: cell.content,
                        row: rows.len(),
                        column: start,
                        rows: height,
                        columns: span,
                    });
                    columns = columns.max(end);
                    column = end;
                }
                for rows in &mut covered {
                    *rows = rows.saturating_sub(1);
                }
                rows.push((index, row));
            }
        }
        let mut grid = Grid {
            cells,
            rows,
            groups,
            columns,
            gaps: spacing(item),
            borders: None,
        };
        if item.style.border_collapse == BorderCollapse::Collapse {
            let borders = self.collapse(item, table, &grid);
            grid.borders = Some(borders);
        }
        grid
    }

    /// Returns what the cells and `col` elements ask for in each column.
    fn columns_of(&mut self, grid: &Grid<'l>, table: &Table) -> Vec<Column> {
        let mut columns = vec![Column::default(); grid.columns];
        let mut index = 0;
        for column in &table.columns {
            for _ in 0..column.span {
                let Some(own) = columns.get_mut(index) else {
                    break;
                };
                index += 1;
                if let Size::Length(length) = &column.style.width {
                    match percent_of(length) {
                        Some(percent) => own.percent = Some(percent),
                        None => {
                            own.most = length.resolve(0.0).max(0.0);
                            own.least = own.most;
                            own.is_fixed = true;
                        }
                    }
                }
            }
        }
        let mut spanning = Vec::new();
        for cell in &grid.cells {
            if self.is_stopped() {
                break;
            }
            let item: &'l LayoutBox = self.tree.get(cell.content);
            let (mut least, mut most) = self.content_widths(cell.content, item);
            let mut percent = None;
            let mut is_fixed = false;
            if let Size::Length(length) = &item.style.width {
                percent = percent_of(length);
                if percent.is_none() {
                    let edges = self.borders(cell.content).plus(&padding(&item.style, 0.0));
                    let width = match item.style.box_sizing {
                        crate::html::css::BoxSizing::Content => length.resolve(0.0) + edges.width(),
                        crate::html::css::BoxSizing::Border => length.resolve(0.0),
                    };
                    least = least.max(width);
                    most = least;
                    is_fixed = true;
                }
            }
            if cell.columns > 1 {
                spanning.push((*cell, least, most, percent));
                continue;
            }
            let own = &mut columns[cell.column];
            own.least = own.least.max(least);
            own.most = if is_fixed == own.is_fixed {
                own.most.max(most)
            } else if is_fixed {
                // A given width counts more than what other cells would like.
                own.least.max(most)
            } else {
                own.most.max(least)
            };
            own.is_fixed |= is_fixed;
            if let Some(percent) = percent {
                own.percent = Some(own.percent.unwrap_or(0.0).max(percent));
            }
        }
        spanning.sort_by_key(|(cell, ..)| cell.columns);
        for (cell, least, most, percent) in spanning {
            let own = &mut columns[cell.column..cell.column + cell.columns];
            let gap = grid.gaps.0 * (cell.columns - 1) as f32;
            if let Some(percent) = percent {
                let known: f32 = own.iter().filter_map(|column| column.percent).sum();
                let open = own.iter().filter(|column| column.percent.is_none()).count();
                let share = ((percent - known) / open.max(1) as f32).max(0.0);
                for column in own.iter_mut().filter(|column| column.percent.is_none()) {
                    column.percent = Some(share).filter(|share| *share > 0.0);
                }
            }
            let has: f32 = own.iter().map(|column| column.least).sum();
            spread(own, least - gap - has, |column| &mut column.least);
            let has: f32 = own.iter().map(|column| column.most).sum();
            spread(own, most - gap - has, |column| &mut column.most);
        }
        for column in &mut columns {
            column.most = column.most.max(column.least);
        }
        columns
    }

    /// Returns the column widths of a table with `table-layout: fixed`.
    fn fixed_widths(&self, grid: &Grid<'_>, table: &Table, room: f32) -> Vec<f32> {
        let mut widths: Vec<Option<f32>> = Vec::with_capacity(grid.columns);
        for column in &table.columns {
            let own = column.style.width.resolve(Some(room));
            widths.extend(std::iter::repeat_n(own, column.span));
        }
        widths.resize(grid.columns, None);
        for cell in grid.cells.iter().take_while(|cell| cell.row == 0) {
            let style = &self.tree.get(cell.content).style;
            let Some(width) = style.width.resolve(Some(room)) else {
                continue;
            };
            let edges = self.borders(cell.content).plus(&padding(style, room));
            let width = match style.box_sizing {
                crate::html::css::BoxSizing::Content => width + edges.width(),
                crate::html::css::BoxSizing::Border => width,
            };
            for own in &mut widths[cell.column..cell.column + cell.columns] {
                own.get_or_insert(width / cell.columns as f32);
            }
        }
        let used: f32 = widths.iter().flatten().sum();
        let open = widths.iter().filter(|width| width.is_none()).count();
        let rest = (room - used).max(0.0);
        if open > 0 {
            let each = rest / open as f32;
            return widths
                .into_iter()
                .map(|width| width.unwrap_or(each))
                .collect();
        }
        let factor = if used > 0.0 {
            (room / used).max(1.0)
        } else {
            1.0
        };
        widths
            .into_iter()
            .map(|width| width.unwrap_or(0.0) * factor)
            .collect()
    }

    /// Says what a page break above a row means.
    fn row_gap(&self, grid: &Grid<'_>, index: usize, y: f32) -> Gap {
        let (Some(before), Some(after)) = (
            index
                .checked_sub(1)
                .and_then(|before| grid.rows.get(before)),
            grid.rows.get(index),
        ) else {
            return Gap::None;
        };
        let (own, other) = (grid.groups[after.0], grid.groups[before.0]);
        let is_same = after.0 == before.0;
        let mut edges = vec![before.1.style.break_after, after.1.style.break_before];
        if !is_same {
            edges.extend([other.style.break_after, own.style.break_before]);
        }
        if let Some(&side) = edges.iter().find(|edge| edge.is_page()) {
            return Gap::Forced { side, next: y };
        }
        let is_kept = is_same && avoids_breaks(&own.style)
            || edges
                .iter()
                .any(|edge| matches!(edge, Break::Avoid | Break::AvoidColumn))
            || other.kind == GroupKind::Head
            || own.kind == GroupKind::Foot && !is_same;
        if is_kept { Gap::Avoid } else { Gap::Allowed }
    }

    /// Adds the backgrounds of columns, row groups, and rows.
    fn bands(
        &self,
        grid: &Grid<'_>,
        table: &Table,
        lefts: &[f32],
        gap: f32,
        mirror: &impl Fn(f32, f32) -> f32,
        parts: &mut TableParts,
    ) {
        let (Some(first), Some(last)) = (parts.rows.first().copied(), parts.rows.last().copied())
        else {
            return;
        };
        let mut bands = Vec::new();
        let mut add = |style: &Arc<Style>, columns: (usize, usize), rows: (f32, f32)| {
            if !style.has_background() {
                return;
            }
            let (Some(left), Some(right)) = (lefts.get(columns.0), lefts.get(columns.1)) else {
                return;
            };
            let width = (right - gap - left).max(0.0);
            // Borders of rows are drawn with those of the cells.
            let mut own = Style::clone(&style.anonymous(Display::Block));
            own.background_color = style.background_color;
            own.color = style.color;
            own.background_image = Arc::clone(&style.background_image);
            own.background_position_x = Arc::clone(&style.background_position_x);
            own.background_position_y = Arc::clone(&style.background_position_y);
            own.background_size = Arc::clone(&style.background_size);
            own.background_repeat = Arc::clone(&style.background_repeat);
            own.border_width = Sides::default();
            bands.push(Placed {
                x: mirror(*left, width),
                y: rows.0,
                fragment: Arc::new(Fragment {
                    style: Arc::new(own),
                    node: None,
                    width,
                    height: rows.1 - rows.0,
                    border: Sides::default(),
                    padding: Sides::default(),
                    first_baseline: None,
                    last_baseline: None,
                    kind: FragmentKind::Flow,
                    children: Vec::new(),
                    pending: Vec::new(),
                    extent: OnceLock::new(),
                }),
                gap: Gap::None,
            });
        };
        let mut index = 0;
        for column in &table.columns {
            let end = (index + column.span).min(grid.columns);
            add(&column.style, (index, end), (first.top, last.bottom));
            index = end;
        }
        let whole = (0, grid.columns);
        let mut start = 0;
        for group in &grid.groups {
            let end = start + group.rows.len();
            if let (Some(top), Some(bottom)) = (
                parts.rows.get(start),
                end.checked_sub(1).and_then(|last| parts.rows.get(last)),
            ) && end > start
            {
                add(&group.style, whole, (top.top, bottom.bottom));
            }
            start = end;
        }
        for ((_, row), part) in grid.rows.iter().zip(&parts.rows) {
            add(&row.style, whole, (part.top, part.bottom));
        }
        parts.bands = bands;
    }

    /// Decides between the borders that meet at each line of the grid, and gives each cell half
    /// of those around it.
    fn collapse(&mut self, item: &LayoutBox, table: &Table, grid: &Grid<'_>) -> Borders {
        let (rows, columns) = (grid.rows.len(), grid.columns);
        let mut borders = Borders {
            vertical: Vec::new(),
            horizontal: Vec::new(),
            outer: Sides::default(),
        };
        if rows == 0 || columns == 0 || rows.saturating_mul(columns) > MAX_COLLAPSED {
            for cell in &grid.cells {
                self.cell_borders.insert(cell.content, Sides::default());
            }
            return borders;
        }
        borders.vertical = vec![None; rows * (columns + 1)];
        borders.horizontal = vec![None; (rows + 1) * columns];
        let is_mirrored = item.style.is_right_to_left();
        // The sides of a style by column order.
        let sides = |style: &Style| {
            let side = |width: f32, kind: BorderStyle, color: CssColor| Edge {
                width,
                style: kind,
                color: color.or_current(style.color),
            };
            let (width, kind, color) = (
                &style.border_width,
                &style.border_style,
                &style.border_color,
            );
            let left = side(width.left, kind.left, color.left);
            let right = side(width.right, kind.right, color.right);
            Sides {
                top: side(width.top, kind.top, color.top),
                bottom: side(width.bottom, kind.bottom, color.bottom),
                left: if is_mirrored { right } else { left },
                right: if is_mirrored { left } else { right },
            }
        };
        let mut owner = vec![usize::MAX; rows * columns];
        for (index, cell) in grid.cells.iter().enumerate() {
            let own = sides(&self.tree.get(cell.content).style);
            for row in cell.row..cell.row + cell.rows {
                offer(
                    &mut borders.vertical[row * (columns + 1) + cell.column],
                    own.left,
                );
                let right = cell.column + cell.columns;
                offer(
                    &mut borders.vertical[row * (columns + 1) + right],
                    own.right,
                );
                for column in cell.column..right {
                    owner[row * columns + column] = index;
                }
            }
            for column in cell.column..cell.column + cell.columns {
                offer(
                    &mut borders.horizontal[cell.row * columns + column],
                    own.top,
                );
                let bottom = cell.row + cell.rows;
                offer(
                    &mut borders.horizontal[bottom * columns + column],
                    own.bottom,
                );
            }
        }
        // Lines inside a cell that spans several rows are not drawn.
        let is_open = |line: usize, column: usize| {
            line == 0
                || line == rows
                || owner[line * columns + column] == usize::MAX
                || owner[line * columns + column] != owner[(line - 1) * columns + column]
        };
        let offer_rows = |borders: &mut Borders, style: &Style, first: usize, end: usize| {
            let own = sides(style);
            for (line, edge) in [(first, own.top), (end, own.bottom)] {
                for column in 0..columns {
                    if is_open(line, column) {
                        offer(&mut borders.horizontal[line * columns + column], edge);
                    }
                }
            }
            for row in first..end {
                offer(&mut borders.vertical[row * (columns + 1)], own.left);
                offer(
                    &mut borders.vertical[row * (columns + 1) + columns],
                    own.right,
                );
            }
        };
        for (index, (_, row)) in grid.rows.iter().enumerate() {
            offer_rows(&mut borders, &row.style, index, index + 1);
        }
        let mut start = 0;
        for group in &grid.groups {
            let end = start + group.rows.len();
            if end > start {
                offer_rows(&mut borders, &group.style, start, end);
            }
            start = end;
        }
        let mut column = 0;
        for part in &table.columns {
            let end = (column + part.span).min(columns);
            let own = sides(&part.style);
            if end > column {
                for row in 0..rows {
                    let is_free = |line: usize| {
                        line == 0
                            || line == columns
                            || owner[row * columns + line] == usize::MAX
                            || owner[row * columns + line] != owner[row * columns + line - 1]
                    };
                    for (line, edge) in [(column, own.left), (end, own.right)] {
                        if is_free(line) {
                            offer(&mut borders.vertical[row * (columns + 1) + line], edge);
                        }
                    }
                }
                for column in column..end {
                    offer(&mut borders.horizontal[column], own.top);
                    offer(&mut borders.horizontal[rows * columns + column], own.bottom);
                }
            }
            column = end;
        }
        offer_rows(&mut borders, &item.style, 0, rows);

        for cell in &grid.cells {
            let (bottom, right) = (cell.row + cell.rows, cell.column + cell.columns);
            let across = |line: usize| line * columns + cell.column..line * columns + right;
            let along = |line: usize| {
                let first = cell.row * (columns + 1) + line;
                borders
                    .vertical
                    .iter()
                    .skip(first)
                    .step_by(columns + 1)
                    .take(cell.rows)
            };
            let own = Sides {
                top: most(borders.horizontal[across(cell.row)].iter()),
                bottom: most(borders.horizontal[across(bottom)].iter()),
                left: most(along(cell.column)),
                right: most(along(right)),
            };
            let own = if is_mirrored {
                Sides {
                    left: own.right,
                    right: own.left,
                    ..own
                }
            } else {
                own
            };
            self.cell_borders.insert(cell.content, own);
        }
        let outer = Sides {
            top: most(borders.horizontal[..columns].iter()),
            bottom: most(borders.horizontal[rows * columns..].iter()),
            left: most(borders.vertical.iter().step_by(columns + 1)),
            right: most(borders.vertical.iter().skip(columns).step_by(columns + 1)),
        };
        borders.outer = outer;
        borders
    }
}

/// Returns the largest part of some borders that lies on one side of their line.
fn most<'e>(edges: impl Iterator<Item = &'e Option<Edge>>) -> f32 {
    edges
        .flatten()
        .filter(|edge| edge.style.is_visible())
        .map(|edge| edge.width / 2.0)
        .fold(0.0, f32::max)
}

/// Lets a border win over the one that is there: `hidden` first, then the wider one, then the
/// more striking style.
fn offer(place: &mut Option<Edge>, edge: Edge) {
    if edge.style == BorderStyle::None {
        return;
    }
    let rank = |style: BorderStyle| match style {
        BorderStyle::Double => 7,
        BorderStyle::Solid => 6,
        BorderStyle::Dashed => 5,
        BorderStyle::Dotted => 4,
        BorderStyle::Ridge => 3,
        BorderStyle::Outset => 2,
        BorderStyle::Groove => 1,
        _ => 0,
    };
    let wins = place.is_none_or(|known| {
        known.style != BorderStyle::Hidden
            && (edge.style == BorderStyle::Hidden
                || edge.width > known.width
                || edge.width == known.width && rank(edge.style) > rank(known.style))
    });
    if wins {
        *place = Some(edge);
    }
}

/// Returns the lines of collapsed borders, joining pieces that look the same.
fn border_lines(
    borders: &Borders,
    grid: &Grid<'_>,
    lefts: &[f32],
    rows: &[RowPart],
    mirror: &impl Fn(f32, f32) -> f32,
) -> Vec<BorderLine> {
    let columns = grid.columns;
    let mut lines: Vec<BorderLine> = Vec::new();
    if borders.horizontal.is_empty() {
        return lines;
    }
    let mut add = |edge: Option<Edge>, from: (f32, f32), to: (f32, f32), continues: bool| {
        let Some(edge) = edge.filter(|edge| edge.style.is_visible() && edge.width > 0.0) else {
            return false;
        };
        if continues
            && let Some(last) = lines.last_mut()
            && (last.width, last.style, last.color) == (edge.width, edge.style, edge.color)
        {
            last.to = to;
            return true;
        }
        lines.push(BorderLine {
            from,
            to,
            width: edge.width,
            style: edge.style,
            color: edge.color,
        });
        true
    };
    let line_y = |line: usize| match rows.get(line) {
        Some(row) => row.top,
        None => rows.last().map_or(0.0, |row| row.bottom),
    };
    for column in 0..=columns {
        let x = mirror(lefts[column], 0.0);
        let mut continues = false;
        for row in 0..rows.len() {
            let edge = borders.vertical[row * (columns + 1) + column];
            continues = add(edge, (x, line_y(row)), (x, line_y(row + 1)), continues);
        }
    }
    for line in 0..=rows.len() {
        let y = line_y(line);
        let mut continues = false;
        for column in 0..columns {
            let edge = borders.horizontal[line * columns + column];
            let (from, to) = (mirror(lefts[column], 0.0), mirror(lefts[column + 1], 0.0));
            continues = add(edge, (from, y), (to, y), continues);
        }
    }
    lines
}

/// Returns the space between the cells of a table.
fn spacing(item: &LayoutBox) -> (f32, f32) {
    match item.style.border_collapse {
        BorderCollapse::Separate => item.style.border_spacing,
        BorderCollapse::Collapse => (0.0, 0.0),
    }
}

/// Whether a cell is aligned with the first lines of the others in its row.
fn is_on_baseline(style: &Style) -> bool {
    !matches!(
        style.vertical_align,
        VerticalAlign::Top | VerticalAlign::Middle | VerticalAlign::Bottom
    )
}

fn percent_of(length: &Length) -> Option<f32> {
    length
        .has_percent()
        .then(|| (length.resolve(1.0) - length.resolve(0.0)).clamp(0.0, 1.0))
}

/// Adds width to columns: first to those without a given width, in proportion to what they have.
fn spread(columns: &mut [Column], extra: f32, field: impl Fn(&mut Column) -> &mut f32) {
    if extra <= 0.0 {
        return;
    }
    let has_open = columns.iter().any(|column| !column.is_fixed);
    let takes = |column: &Column| !has_open || !column.is_fixed;
    let count = columns.iter().filter(|column| takes(column)).count();
    let total: f32 = columns
        .iter()
        .filter(|column| takes(column))
        .map(|column| column.most)
        .sum();
    for column in columns.iter_mut().filter(|column| takes(column)) {
        let share = if total > 0.0 {
            column.most / total
        } else {
            1.0 / count as f32
        };
        *field(column) += extra * share;
    }
}

/// Divides the width of a table among its columns.
fn share(columns: &[Column], room: f32) -> Vec<f32> {
    let percent = |column: &Column| {
        column
            .percent
            .map(|percent| (percent * room).max(column.least))
    };
    // Each guess gives more columns the width they would like.
    let guesses: [Vec<f32>; 4] = [
        columns.iter().map(|column| column.least).collect(),
        columns
            .iter()
            .map(|column| percent(column).unwrap_or(column.least))
            .collect(),
        columns
            .iter()
            .map(|column| {
                percent(column).unwrap_or(if column.is_fixed {
                    column.most
                } else {
                    column.least
                })
            })
            .collect(),
        columns
            .iter()
            .map(|column| percent(column).unwrap_or(column.most))
            .collect(),
    ];
    let sums = [0, 1, 2, 3].map(|index| guesses[index].iter().sum::<f32>());
    if room <= sums[0] {
        let [least, ..] = guesses;
        return least;
    }
    for index in 1..guesses.len() {
        if room <= sums[index] {
            let part = (room - sums[index - 1]) / (sums[index] - sums[index - 1]).max(f32::EPSILON);
            return guesses[index - 1]
                .iter()
                .zip(&guesses[index])
                .map(|(less, more)| less + (more - less) * part)
                .collect();
        }
    }
    let [.., mut widths] = guesses;
    let extra = room - sums[3];
    // What is left goes to the columns with the fewest wishes.
    fn is_open(column: &Column) -> bool {
        column.percent.is_none() && !column.is_fixed
    }
    fn is_non_percent(column: &Column) -> bool {
        column.percent.is_none()
    }
    fn any_column(_: &Column) -> bool {
        true
    }
    let kinds: [fn(&Column) -> bool; 3] = [is_open, is_non_percent, any_column];
    let takes = kinds
        .into_iter()
        .find(|takes| columns.iter().any(takes))
        .unwrap_or(any_column);
    let total: f32 = columns
        .iter()
        .filter(|column| takes(column))
        .map(|column| column.most)
        .sum();
    let count = columns.iter().filter(|column| takes(column)).count();
    for (width, column) in widths.iter_mut().zip(columns) {
        if takes(column) {
            *width += if total > 0.0 {
                extra * column.most / total
            } else {
                extra / count as f32
            };
        }
    }
    widths
}

fn empty(item: &LayoutBox, width: f32) -> Fragment {
    Fragment {
        style: Arc::clone(&item.style),
        node: item.node,
        width,
        height: 0.0,
        border: Sides::default(),
        padding: Sides::default(),
        first_baseline: None,
        last_baseline: None,
        kind: FragmentKind::Flow,
        children: Vec::new(),
        pending: Vec::new(),
        extent: OnceLock::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(least: f32, most: f32, percent: Option<f32>, is_fixed: bool) -> Column {
        Column {
            least,
            most,
            percent,
            is_fixed,
        }
    }

    #[test]
    fn columns_share_the_width_of_a_table() {
        let columns = [
            column(10.0, 30.0, None, false),
            column(20.0, 20.0, None, true),
        ];
        assert_eq!(share(&columns, 10.0), [10.0, 20.0]);
        assert_eq!(share(&columns, 40.0), [20.0, 20.0]);
        assert_eq!(share(&columns, 80.0), [60.0, 20.0]);
        let columns = [
            column(10.0, 30.0, Some(0.5), false),
            column(10.0, 30.0, None, false),
        ];
        assert_eq!(share(&columns, 100.0), [50.0, 50.0]);
    }

    #[test]
    fn the_more_striking_border_wins() {
        let edge = |width: f32, style: BorderStyle| Edge {
            width,
            style,
            color: Rgba::BLACK,
        };
        let mut place = None;
        offer(&mut place, edge(1.0, BorderStyle::Dotted));
        offer(&mut place, edge(1.0, BorderStyle::Solid));
        assert_eq!(place, Some(edge(1.0, BorderStyle::Solid)));
        offer(&mut place, edge(2.0, BorderStyle::Dotted));
        assert_eq!(place, Some(edge(2.0, BorderStyle::Dotted)));
        offer(&mut place, edge(0.0, BorderStyle::Hidden));
        offer(&mut place, edge(9.0, BorderStyle::Solid));
        assert_eq!(place, Some(edge(0.0, BorderStyle::Hidden)));
    }
}
