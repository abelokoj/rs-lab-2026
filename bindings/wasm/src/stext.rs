//! WebAssembly bindings for `StructuredText` extraction, selection, search, walking, and
//! multi-format export (plain text, flat text, HTML, XHTML, XML, JSON, Markdown, CSV).

use rupdf::Page as CorePage;
use rupdf_core::{CancelToken, Point, Rect};
use rupdf_display::DisplayList as CoreDisplayList;
use rupdf_stext::{
    Block, BlockContent, OutputFormat as StextOutputFormat, OutputOptions, SearchOptions, Searcher,
    SelectionMode, StextOptions, TextPage,
};
use serde::Serialize;
use wasm_bindgen::prelude::*;

use crate::error::{WasmResult, to_js_error};
use crate::history::{quad_to_array, rect_to_array};

/// Extracted structured reading-order text page.
#[wasm_bindgen]
pub struct StructuredText {
    inner: TextPage,
}

#[wasm_bindgen]
impl StructuredText {
    /// Searches this structured text page and returns JSON quad groups `[[[ul_x..lr_y]]]`.
    #[wasm_bindgen(js_name = searchJson)]
    pub fn search_json(&self, needle: &str) -> Result<String, JsError> {
        self.search_json_inner(needle).map_err(to_js_error)
    }

    /// Returns highlight quads between `(ax, ay)` and `(bx, by)` as JSON `[[ul_x..lr_y]]`.
    #[wasm_bindgen(js_name = highlightJson)]
    pub fn highlight_json(&self, ax: f32, ay: f32, bx: f32, by: f32) -> Result<String, JsError> {
        let quads: Vec<[f32; 8]> = self
            .inner
            .highlight(Point::new(ax, ay), Point::new(bx, by))
            .into_iter()
            .map(quad_to_array)
            .collect();
        serde_json::to_string(&quads).map_err(|e| to_js_error(e.into()))
    }

    /// Copies text selected between `(ax, ay)` and `(bx, by)` (`mode`: `0`=char, `1`=word, `2`=line, `3`=block).
    #[must_use]
    pub fn copy(&self, ax: f32, ay: f32, bx: f32, by: f32, mode: i32) -> String {
        let sel_mode = match mode {
            1 => SelectionMode::Word,
            2 => SelectionMode::Line,
            3 => SelectionMode::Block,
            _ => SelectionMode::Character,
        };
        let sel = self
            .inner
            .select(Point::new(ax, ay), Point::new(bx, by), sel_mode);
        self.inner.copy(sel.chars)
    }

    /// Copies all text inside `[x0, y0, x1, y1]`.
    #[wasm_bindgen(js_name = copyArea)]
    #[must_use]
    pub fn copy_area(&self, x0: f32, y0: f32, x1: f32, y1: f32) -> String {
        self.inner.copy_area(Rect::new(x0, y0, x1, y1))
    }

    /// Snaps a selection between `(ax, ay)` and `(bx, by)` using `mode`
    /// (`0`=char, `1`=word, `2`=line, `3`=block) and returns JSON `{start, end, quads, text}`.
    #[wasm_bindgen(js_name = snapSelectionJson)]
    pub fn snap_selection_json(
        &self,
        ax: f32,
        ay: f32,
        bx: f32,
        by: f32,
        mode: i32,
    ) -> Result<String, JsError> {
        self.snap_selection_json_inner(ax, ay, bx, by, mode)
            .map_err(to_js_error)
    }

    /// Exports structured text as plain reading-order text.
    #[wasm_bindgen(js_name = asText)]
    pub fn as_text(&self) -> Result<String, JsError> {
        self.format_inner(StextOutputFormat::Text, 0)
            .map_err(to_js_error)
    }

    /// Exports structured text as HTML.
    #[wasm_bindgen(js_name = asHTML)]
    pub fn as_html(&self) -> Result<String, JsError> {
        self.format_inner(StextOutputFormat::Html, 0)
            .map_err(to_js_error)
    }

    /// Exports structured text as XHTML.
    #[wasm_bindgen(js_name = asXHTML)]
    pub fn as_xhtml(&self) -> Result<String, JsError> {
        self.format_inner(StextOutputFormat::Xhtml, 0)
            .map_err(to_js_error)
    }

    /// Exports structured text as XML.
    #[wasm_bindgen(js_name = asXML)]
    pub fn as_xml(&self) -> Result<String, JsError> {
        self.format_inner(StextOutputFormat::Xml, 0)
            .map_err(to_js_error)
    }

    /// Exports structured text as JSON.
    #[wasm_bindgen(js_name = asJSON)]
    pub fn as_json(&self) -> Result<String, JsError> {
        self.format_inner(StextOutputFormat::Json, 0)
            .map_err(to_js_error)
    }

    /// Exports structured text as Markdown.
    #[wasm_bindgen(js_name = asMarkdown)]
    pub fn as_markdown(&self) -> Result<String, JsError> {
        self.format_inner(StextOutputFormat::Markdown, 0)
            .map_err(to_js_error)
    }

    /// Exports detected tables as CSV.
    #[wasm_bindgen(js_name = asCSV)]
    pub fn as_csv(&self) -> Result<String, JsError> {
        self.format_inner(StextOutputFormat::Csv, 0)
            .map_err(to_js_error)
    }

    /// Serializes full block/line/character structure as JSON for JS/TS `StructuredTextWalker`.
    #[wasm_bindgen(js_name = walkJson)]
    pub fn walk_json(&self) -> Result<String, JsError> {
        self.walk_json_inner().map_err(to_js_error)
    }
}

impl StructuredText {
    /// Extracts structured text from a [`CorePage`] (host-testable).
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::WasmError`] on option parsing or extraction failure.
    pub fn from_page_inner(page: &CorePage, options: Option<&str>) -> WasmResult<Self> {
        let opts = parse_stext_options(options)?;
        let tp = page.text_with(&opts, &CancelToken::new())?;
        Ok(Self { inner: tp })
    }

    /// Extracts structured text from a [`CoreDisplayList`] (host-testable).
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::WasmError`] on option parsing or extraction failure.
    pub fn from_display_list_inner(
        list: &CoreDisplayList,
        options: Option<&str>,
    ) -> WasmResult<Self> {
        let opts = parse_stext_options(options)?;
        let tp = TextPage::from_display_list(list, &opts, &CancelToken::new())?;
        Ok(Self { inner: tp })
    }

    /// Pure-Rust search JSON helper.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::WasmError`] on invalid needle or serialization failure.
    pub fn search_json_inner(&self, needle: &str) -> WasmResult<String> {
        let searcher = Searcher::new([needle], &SearchOptions::default())?;
        let hits = searcher.search_page(&self.inner, 0);
        let quads: Vec<Vec<[f32; 8]>> = hits
            .into_iter()
            .map(|h| h.quads.into_iter().map(quad_to_array).collect())
            .collect();
        Ok(serde_json::to_string(&quads)?)
    }

    /// Pure-Rust format exporter.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::WasmError`] on formatting failure.
    pub fn format_inner(
        &self,
        format: StextOutputFormat,
        page_number: usize,
    ) -> WasmResult<String> {
        let mut out = Vec::new();
        self.inner
            .write_to(&mut out, format, page_number, &OutputOptions::default())?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// Pure-Rust walk JSON serializer.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::WasmError`] on serialization failure.
    pub fn walk_json_inner(&self) -> WasmResult<String> {
        let blocks = serialize_blocks(&self.inner, self.inner.blocks());
        Ok(serde_json::to_string(&blocks)?)
    }

    /// Pure-Rust snapped selection JSON serializer.
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::WasmError`] on serialization failure.
    pub fn snap_selection_json_inner(
        &self,
        ax: f32,
        ay: f32,
        bx: f32,
        by: f32,
        mode: i32,
    ) -> WasmResult<String> {
        #[derive(Serialize)]
        struct SnapSelectionDto {
            start: [f32; 2],
            end: [f32; 2],
            quads: Vec<[f32; 8]>,
            text: String,
        }
        let sel_mode = match mode {
            1 => SelectionMode::Word,
            2 => SelectionMode::Line,
            3 => SelectionMode::Block,
            _ => SelectionMode::Character,
        };
        let sel = self
            .inner
            .select(Point::new(ax, ay), Point::new(bx, by), sel_mode);
        let text = self.inner.copy(sel.chars.clone());
        let quads: Vec<[f32; 8]> = if sel.chars.is_empty() {
            Vec::new()
        } else {
            self.inner
                .highlight(sel.start, sel.end)
                .into_iter()
                .map(quad_to_array)
                .collect()
        };
        Ok(serde_json::to_string(&SnapSelectionDto {
            start: [sel.start.x, sel.start.y],
            end: [sel.end.x, sel.end.y],
            quads,
            text,
        })?)
    }
}

#[derive(Serialize)]
struct WalkCharDto {
    c: u32,
    origin: [f32; 2],
    quad: [f32; 8],
    size: f32,
    argb: u32,
    font_name: String,
    bidi: u8,
}

#[derive(Serialize)]
struct WalkLineDto {
    bbox: [f32; 4],
    wmode: i32,
    dir: [f32; 2],
    chars: Vec<WalkCharDto>,
}

#[derive(Serialize)]
struct WalkBlockDto {
    kind: &'static str,
    bbox: [f32; 4],
    lines: Vec<WalkLineDto>,
    structure_name: Option<String>,
    children: Vec<Self>,
}

fn serialize_blocks(page: &TextPage, blocks: &[Block]) -> Vec<WalkBlockDto> {
    blocks
        .iter()
        .map(|block| match &block.content {
            BlockContent::Text(tb) => {
                let lines = page
                    .block_lines(tb)
                    .iter()
                    .map(|line| {
                        let chars = page
                            .line_chars(line)
                            .iter()
                            .map(|ch| {
                                let font_name = page
                                    .font(ch.font)
                                    .map(|f| f.name.clone())
                                    .unwrap_or_default();
                                let argb = ((u32::from(ch.color.a)) << 24)
                                    | ((u32::from(ch.color.r)) << 16)
                                    | ((u32::from(ch.color.g)) << 8)
                                    | u32::from(ch.color.b);
                                WalkCharDto {
                                    c: u32::from(ch.c),
                                    origin: [ch.origin.x, ch.origin.y],
                                    quad: quad_to_array(ch.quad),
                                    size: ch.size,
                                    argb,
                                    font_name,
                                    bidi: ch.bidi_level,
                                }
                            })
                            .collect();
                        WalkLineDto {
                            bbox: rect_to_array(line.bbox),
                            wmode: i32::from(
                                line.writing_mode == rupdf_font::WritingMode::Vertical,
                            ),
                            dir: [line.direction.x, line.direction.y],
                            chars,
                        }
                    })
                    .collect();
                WalkBlockDto {
                    kind: "text",
                    bbox: rect_to_array(block.bbox),
                    lines,
                    structure_name: None,
                    children: Vec::new(),
                }
            }
            BlockContent::Image(_) => WalkBlockDto {
                kind: "image",
                bbox: rect_to_array(block.bbox),
                lines: Vec::new(),
                structure_name: None,
                children: Vec::new(),
            },
            BlockContent::Structure(sb) => WalkBlockDto {
                kind: "structure",
                bbox: rect_to_array(block.bbox),
                lines: Vec::new(),
                structure_name: Some(sb.name.to_string()),
                children: serialize_blocks(page, &sb.children),
            },
            BlockContent::Grid(table) => {
                let children = table
                    .cells
                    .iter()
                    .flat_map(|cell| serialize_blocks(page, &cell.blocks))
                    .collect();
                WalkBlockDto {
                    kind: "table",
                    bbox: rect_to_array(block.bbox),
                    lines: Vec::new(),
                    structure_name: None,
                    children,
                }
            }
            _ => WalkBlockDto {
                kind: "vector",
                bbox: rect_to_array(block.bbox),
                lines: Vec::new(),
                structure_name: None,
                children: Vec::new(),
            },
        })
        .collect()
}

fn parse_stext_options(raw: Option<&str>) -> WasmResult<StextOptions> {
    match raw {
        Some(text) if !text.trim().is_empty() => {
            let (opts, _warnings) = StextOptions::parse(text)?;
            Ok(opts)
        }
        _ => Ok(StextOptions::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stext_extracts_empty_display_list_cleanly() {
        let list = CoreDisplayList::builder(Rect::new(0.0, 0.0, 200.0, 200.0)).finish();
        let st =
            StructuredText::from_display_list_inner(&list, Some("dehyphenate")).expect("stext");
        assert!(
            st.format_inner(StextOutputFormat::Text, 0)
                .expect("text")
                .is_empty()
        );
        assert_eq!(st.walk_json_inner().expect("walk"), "[]");
    }
}
