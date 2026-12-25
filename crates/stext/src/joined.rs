//! Tables that continue on the next page, and the text of table cells.

use crate::{Block, BlockContent, Cell, Table, TextPage, TextRole, Tuning};

/// The part of a table that is on one page.
#[derive(Debug, Clone, Copy)]
pub struct TablePart<'page> {
    /// Position of the page in the list given to [`join_tables`].
    pub page: usize,
    /// The table on that page.
    pub table: &'page Table,
    /// Number of rows at its top that repeat the header of the first part.
    pub repeated_rows: usize,
}

/// Finds the tables of consecutive pages and joins those that continue from page to page.
///
/// Each result holds the parts of one table in order. A table continues when it is the last content
/// of a page, the next page starts with a table, and their columns are equally wide.
#[must_use]
pub fn join_tables<'page>(
    pages: &[&'page TextPage],
    tuning: &Tuning,
) -> Vec<Vec<TablePart<'page>>> {
    let mut joined: Vec<Vec<TablePart<'page>>> = Vec::new();
    let mut joiner = TableJoiner::default();
    for (number, &page) in pages.iter().enumerate() {
        let mut continued = joiner.next_page(page, tuning);
        for table in page.tables() {
            // Only the first table of a page can continue one.
            let repeated = continued.take();
            let part = TablePart {
                page: number,
                table,
                repeated_rows: repeated.unwrap_or(0),
            };
            match joined.last_mut().filter(|_| repeated.is_some()) {
                Some(parts) => parts.push(part),
                None => joined.push(vec![part]),
            }
        }
    }
    joined
}

/// Remembers the table at the end of the last page.
#[derive(Debug, Clone, Default)]
pub(crate) struct TableJoiner(Option<OpenTable>);

/// A table that may continue.
#[derive(Debug, Clone)]
struct OpenTable {
    /// Distances of the column edges from the left side of the table.
    columns: Vec<f32>,
    /// Text of the first rows of its first part.
    header: Vec<Vec<String>>,
}

impl TableJoiner {
    /// Returns `Some` if the first table of `page` continues the last one of the page before, with
    /// the number of rows that repeat its header.
    pub(crate) fn next_page(&mut self, page: &TextPage, tuning: &Tuning) -> Option<usize> {
        let content = content(page);
        let (first, last) = (as_table(content.first()), as_table(content.last()));
        let open = self.0.take().filter(|open| {
            first.is_some_and(|table| open.has_columns_of(table, tuning.table_edge_tolerance))
        });
        let repeated = open.as_ref().zip(first).map(|(open, table)| {
            let rows = page.table_rows(table);
            let is_repeated = rows.len() >= open.header.len()
                && open
                    .header
                    .iter()
                    .zip(&rows)
                    .all(|(header, row)| *header == page.row_text(row));
            if is_repeated { open.header.len() } else { 0 }
        });
        self.0 = match open {
            // The page holds nothing but the rest of the table.
            Some(open) if content.len() == 1 => Some(open),
            _ => last.map(|table| OpenTable::new(page, table)),
        };
        repeated
    }
}

impl OpenTable {
    fn new(page: &TextPage, table: &Table) -> Self {
        let rows = page.table_rows(table);
        let count = (table.header_rows as usize).max(1);
        Self {
            columns: widths(table),
            header: rows
                .iter()
                .take(count)
                .map(|row| page.row_text(row))
                .collect(),
        }
    }

    fn has_columns_of(&self, table: &Table, tolerance: f32) -> bool {
        let columns = widths(table);
        columns.len() == self.columns.len()
            && columns
                .iter()
                .zip(&self.columns)
                .all(|(a, b)| (a - b).abs() <= tolerance)
    }
}

fn as_table<'page>(block: Option<&&'page Block>) -> Option<&'page Table> {
    match block.map(|block| &block.content) {
        Some(BlockContent::Grid(table)) => Some(table),
        _ => None,
    }
}

fn widths(table: &Table) -> Vec<f32> {
    let left = table.column_edges.first().copied().unwrap_or(0.0);
    table.column_edges.iter().map(|edge| edge - left).collect()
}

/// Returns the blocks of a page that belong to its content, without what repeats on every page.
fn content(page: &TextPage) -> Vec<&Block> {
    fn collect<'page>(blocks: &'page [Block], found: &mut Vec<&'page Block>) {
        for block in blocks {
            match &block.content {
                BlockContent::Structure(structure) => collect(&structure.children, found),
                BlockContent::Text(text) => {
                    let is_margin = matches!(
                        text.role,
                        TextRole::Header | TextRole::Footer | TextRole::Footnote
                    );
                    if !is_margin {
                        found.push(block);
                    }
                }
                BlockContent::Image(_) | BlockContent::Grid(_) => found.push(block),
                BlockContent::Vector(_) => {}
            }
        }
    }
    let mut found = Vec::new();
    collect(page.blocks(), &mut found);
    found
}

impl TextPage {
    /// Returns the text of a table cell as running text.
    #[must_use]
    pub fn cell_text(&self, cell: &Cell) -> String {
        let mut text = String::new();
        for block in &cell.blocks {
            if let BlockContent::Text(block) = &block.content {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.extend(
                    self.running_text(self.block_lines(block))
                        .iter()
                        .map(|ch| ch.c),
                );
            }
        }
        text
    }

    /// Returns the cells of a table by row and column. A merged cell is only at its first place.
    pub(crate) fn table_rows<'page>(&self, table: &'page Table) -> Vec<Vec<Option<&'page Cell>>> {
        let mut rows = vec![vec![None; table.columns()]; table.rows()];
        for cell in &table.cells {
            let place = rows
                .get_mut(cell.row as usize)
                .and_then(|row| row.get_mut(cell.column as usize));
            if let Some(place) = place {
                *place = Some(cell);
            }
        }
        rows
    }

    pub(crate) fn row_text(&self, row: &[Option<&Cell>]) -> Vec<String> {
        row.iter()
            .map(|cell| cell.map_or_else(String::new, |cell| self.cell_text(cell)))
            .collect()
    }
}
