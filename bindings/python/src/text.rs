//! Structured text extraction, table inspection, and search results:
//! `TextPage`, `Table`, and `SearchHit`.

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use rupdf_core::{Point, Rect};
use rupdf_stext::{
    Block, BlockContent, OutputFormat as StextFormat, OutputOptions, SearchHit, SearchOptions,
    Searcher, SelectionMode, Table, TableKind, TextPage,
};

use crate::error::{map_io_err, map_rupdf_err};
use crate::geometry::{PyPoint, PyQuad, PyRect};

fn parse_stext_format(name: &str) -> PyResult<StextFormat> {
    match name.trim().to_ascii_lowercase().as_str() {
        "text" | "txt" | "plain" => Ok(StextFormat::Text),
        "flat" | "flat-text" | "flattext" => Ok(StextFormat::FlatText),
        "html" => Ok(StextFormat::Html),
        "xhtml" => Ok(StextFormat::Xhtml),
        "xml" | "stext" | "stext.xml" => Ok(StextFormat::Xml),
        "json" | "stext.json" => Ok(StextFormat::Json),
        "markdown" | "md" => Ok(StextFormat::Markdown),
        "csv" => Ok(StextFormat::Csv),
        _ => Err(PyValueError::new_err(format!(
            "unknown text extraction format: {name}"
        ))),
    }
}

fn parse_selection_mode(name: &str) -> PyResult<SelectionMode> {
    match name.trim().to_ascii_lowercase().as_str() {
        "char" | "character" => Ok(SelectionMode::Character),
        "word" => Ok(SelectionMode::Word),
        "line" => Ok(SelectionMode::Line),
        "block" => Ok(SelectionMode::Block),
        _ => Err(PyValueError::new_err(format!(
            "unknown selection mode: {name}"
        ))),
    }
}

fn collect_blocks_text(page: &TextPage, blocks: &[Block], out: &mut Vec<String>) {
    for block in blocks {
        match &block.content {
            BlockContent::Text(tb) => {
                for line in page.block_lines(tb) {
                    out.push(page.line_text(line));
                }
            }
            BlockContent::Structure(sb) => collect_blocks_text(page, &sb.children, out),
            _ => {}
        }
    }
}

/// One search match on a page, with its highlighted quadrilaterals.
#[pyclass(name = "SearchHit")]
#[derive(Debug, Clone)]
pub struct PySearchHit {
    pub(crate) inner: SearchHit,
}

impl From<SearchHit> for PySearchHit {
    fn from(inner: SearchHit) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PySearchHit {
    /// 0-based page index where the match occurred.
    #[getter]
    const fn page(&self) -> usize {
        self.inner.page
    }

    /// Which needle matched (0-based index into the query list).
    #[getter]
    const fn needle(&self) -> usize {
        self.inner.needle
    }

    /// Per-line highlight quadrilaterals covering the matched span.
    #[getter]
    fn quads(&self) -> Vec<PyQuad> {
        self.inner.quads.iter().copied().map(PyQuad::from).collect()
    }

    /// Tight bounding rectangle enclosing all match quadrilaterals.
    #[getter]
    fn rect(&self) -> PyRect {
        let bounds = self
            .inner
            .quads
            .iter()
            .fold(Rect::INVALID, |acc, q| acc.enclose(q.bounds()));
        PyRect::from(if bounds.is_valid() {
            bounds
        } else {
            Rect::default()
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "SearchHit(page={}, quads={})",
            self.inner.page,
            self.inner.quads.len()
        )
    }
}

/// A detected structured table on a [`PyTextPage`].
#[pyclass(name = "Table")]
#[derive(Debug, Clone)]
pub struct PyTable {
    page: TextPage,
    table: Table,
}

#[pymethods]
impl PyTable {
    #[getter]
    fn rows(&self) -> usize {
        self.table.rows()
    }

    #[getter]
    fn columns(&self) -> usize {
        self.table.columns()
    }

    #[getter]
    const fn header_rows(&self) -> u32 {
        self.table.header_rows
    }

    #[getter]
    fn kind(&self) -> &'static str {
        match self.table.kind {
            TableKind::Ruled => "ruled",
            TableKind::PartlyRuled => "partly_ruled",
            TableKind::Unruled => "unruled",
            _ => "unknown",
        }
    }

    #[getter]
    fn column_edges(&self) -> Vec<f32> {
        self.table.column_edges.clone()
    }

    #[getter]
    fn row_edges(&self) -> Vec<f32> {
        self.table.row_edges.clone()
    }

    #[getter]
    fn bbox(&self) -> PyRect {
        let bounds = self
            .table
            .cells
            .iter()
            .fold(Rect::INVALID, |acc, c| acc.enclose(c.bbox));
        PyRect::from(if bounds.is_valid() {
            bounds
        } else {
            Rect::default()
        })
    }

    /// Exports this table as RFC 4180 CSV text.
    fn to_csv(&self) -> PyResult<String> {
        let mut out = Vec::new();
        self.page
            .write_table(&self.table, &mut out)
            .map_err(map_io_err)?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// Extracts cell contents as a 2D `list[list[str]]` (`rows x columns`).
    fn extract(&self) -> Vec<Vec<String>> {
        let nrows = self.table.rows();
        let ncols = self.table.columns();
        let mut grid = vec![vec![String::new(); ncols]; nrows];
        for cell in &self.table.cells {
            let mut lines = Vec::new();
            collect_blocks_text(&self.page, &cell.blocks, &mut lines);
            let text = lines.join("\n");
            let r = cell.row as usize;
            let c = cell.column as usize;
            if r < nrows && c < ncols {
                grid[r][c] = text;
            }
        }
        grid
    }

    /// Returns metadata and text for the cell covering `(row, column)`, or `None`.
    fn cell<'py>(
        &self,
        py: Python<'py>,
        row: usize,
        column: usize,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let Some(cell) = self.table.cell(row, column) else {
            return Ok(None);
        };
        let mut lines = Vec::new();
        collect_blocks_text(&self.page, &cell.blocks, &mut lines);
        let d = PyDict::new(py);
        d.set_item("row", cell.row)?;
        d.set_item("column", cell.column)?;
        d.set_item("row_span", cell.row_span)?;
        d.set_item("column_span", cell.column_span)?;
        d.set_item("bbox", PyRect::from(cell.bbox))?;
        d.set_item("text", lines.join("\n"))?;
        Ok(Some(d))
    }

    fn __repr__(&self) -> String {
        format!(
            "Table(rows={}, columns={}, kind={:?})",
            self.rows(),
            self.columns(),
            self.kind()
        )
    }
}

/// Structured reading-order text, blocks, lines, tables, selection, and search for one page.
#[pyclass(name = "TextPage")]
#[derive(Debug, Clone)]
pub struct PyTextPage {
    pub(crate) inner: TextPage,
    pub(crate) page_index: usize,
}

#[pymethods]
impl PyTextPage {
    #[getter]
    fn bounds(&self) -> PyRect {
        PyRect::from(self.inner.bounds())
    }

    #[getter]
    fn rect(&self) -> PyRect {
        PyRect::from(self.inner.bounds())
    }

    /// Formats the page into `"text"`, `"flat"`, `"html"`, `"xhtml"`, `"xml"`, `"json"`,
    /// `"markdown"`, or `"csv"`.
    #[pyo3(signature = (format = "text"))]
    pub(crate) fn extract(&self, format: &str) -> PyResult<String> {
        let fmt = parse_stext_format(format)?;
        let mut out = Vec::new();
        self.inner
            .write_to(&mut out, fmt, self.page_index, &OutputOptions::default())
            .map_err(map_io_err)?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// Shortcut for `extract("text")`.
    fn extract_text(&self) -> PyResult<String> {
        self.extract("text")
    }

    /// Shortcut for `extract("markdown")`.
    fn extract_markdown(&self) -> PyResult<String> {
        self.extract("markdown")
    }

    /// Shortcut for `extract("html")`.
    fn extract_html(&self) -> PyResult<String> {
        self.extract("html")
    }

    /// Shortcut for `extract("json")`.
    fn extract_json(&self) -> PyResult<String> {
        self.extract("json")
    }

    /// Returns all lines in reading order as dicts `{text, bbox, font_size, starts_block}`.
    fn lines<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for line in self.inner.lines() {
            let d = PyDict::new(py);
            d.set_item("text", self.inner.line_text(line))?;
            d.set_item("bbox", PyRect::from(line.bbox))?;
            d.set_item("font_size", line.size)?;
            d.set_item("starts_block", line.starts_block)?;
            list.append(d)?;
        }
        Ok(list)
    }

    /// Returns all top-level blocks as dicts `{kind, bbox, text}` (when text block).
    fn blocks<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let list = PyList::empty(py);
        for block in self.inner.blocks() {
            let d = PyDict::new(py);
            d.set_item("bbox", PyRect::from(block.bbox))?;
            let kind = match &block.content {
                BlockContent::Text(tb) => {
                    let lines: Vec<String> = self
                        .inner
                        .block_lines(tb)
                        .iter()
                        .map(|l| self.inner.line_text(l))
                        .collect();
                    d.set_item("text", lines.join("\n"))?;
                    d.set_item("role", tb.role.name())?;
                    "text"
                }
                BlockContent::Image(_) => "image",
                BlockContent::Vector(_) => "vector",
                BlockContent::Structure(sb) => {
                    d.set_item("name", sb.name.as_ref())?;
                    "structure"
                }
                BlockContent::Grid(_) => "table",
                _ => "other",
            };
            d.set_item("kind", kind)?;
            list.append(d)?;
        }
        Ok(list)
    }

    /// Returns all detected [`PyTable`] instances on this page.
    fn tables(&self) -> Vec<PyTable> {
        self.inner
            .tables()
            .cloned()
            .map(|table| PyTable {
                page: self.inner.clone(),
                table,
            })
            .collect()
    }

    /// Copies text selected between points `a` and `b` using `mode` (`"char"`, `"word"`,
    /// `"line"`, `"block"`).
    #[pyo3(signature = (a, b, mode = "char"))]
    fn copy_selection(&self, a: PyPoint, b: PyPoint, mode: &str) -> PyResult<String> {
        let sel_mode = parse_selection_mode(mode)?;
        let sel = self.inner.select(Point::from(a), Point::from(b), sel_mode);
        Ok(self.inner.copy(sel.chars))
    }

    /// Returns highlight quadrilaterals for the selection between `a` and `b`.
    fn highlight(&self, a: PyPoint, b: PyPoint) -> Vec<PyQuad> {
        self.inner
            .highlight(Point::from(a), Point::from(b))
            .into_iter()
            .map(PyQuad::from)
            .collect()
    }

    /// Searches this text page for `needle` (supports optional `options` string such as
    /// `"case-sensitive,regex"`).
    #[pyo3(signature = (needle, options = None))]
    fn search(&self, needle: &str, options: Option<&str>) -> PyResult<Vec<PySearchHit>> {
        let search_opts = match options {
            Some(s) if !s.trim().is_empty() => {
                SearchOptions::parse(s)
                    .map_err(|e| PyValueError::new_err(e.to_string()))?
                    .0
            }
            _ => SearchOptions::default(),
        };
        let searcher = Searcher::new([needle], &search_opts)
            .map_err(|e| map_rupdf_err(rupdf::Error::from(e)))?;
        Ok(searcher
            .search_page(&self.inner, self.page_index)
            .into_iter()
            .map(PySearchHit::from)
            .collect())
    }

    fn __str__(&self) -> PyResult<String> {
        self.extract("text")
    }

    fn __repr__(&self) -> String {
        format!(
            "TextPage(page={}, blocks={}, lines={})",
            self.page_index,
            self.inner.blocks().len(),
            self.inner.lines().len()
        )
    }
}
