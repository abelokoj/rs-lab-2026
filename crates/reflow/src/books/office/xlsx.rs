//! Microsoft Excel (`XLSX`, `ECMA-376` `SpreadsheetML`).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_core::xml::{Node, escape_attribute};
use rupdf_display::{MetadataKey, PagedDocument};

use super::super::markup::{self, Css, Pt, font_family, push_text};
use super::super::package::{Package, Relationships, related};
use super::{
    MAX_CELLS, MAX_COLS, MAX_ROWS, MAX_SHEETS, Theme, apply_shade, apply_tint, attr_local,
    excel_serial_to_datetime, format_rgb, ooxml_metadata, parse_hex_rgb,
};
use crate::html::{Book, Chapter, HtmlSource, PageSizing, TocEntry};
use crate::{OpenOptions, ReflowError};

/// Base style sheet for spreadsheet chapters.
const BASE_CSS: &str = "body { font-family: \"Calibri\", sans-serif; font-size: 9.5pt; margin: 0; }
h2.sheet-title { font-size: 12pt; margin: 0 0 6pt 0; break-after: avoid; }
table.sheet { border-collapse: collapse; table-layout: fixed; }
table.sheet td { border: 0.5pt solid #d9d9d9; padding: 2pt 4pt; vertical-align: bottom; overflow: hidden; }";

/// Opens an `XLSX` workbook, turning each visible worksheet into a chapter.
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] for password-protected workbooks,
/// [`ReflowError::Unsupported`] for legacy binary `.xls` files, or
/// [`ReflowError::Corrupt`] if `xl/workbook.xml` is missing or contains no sheets.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let package = Package::open(data, options)?;
    let root_rels = package.relationships("");
    let wb_path = related(&root_rels, "officeDocument")
        .unwrap_or("xl/workbook.xml")
        .to_owned();
    let wb_doc = package
        .xml(&wb_path)
        .ok_or(ReflowError::Corrupt("missing xl/workbook.xml"))?;
    let wb_root = wb_doc
        .root()
        .ok_or(ReflowError::Corrupt("empty xl/workbook.xml"))?;

    let date_1904 = wb_root
        .child("workbookPr")
        .and_then(|p| attr_local(p, "date1904"))
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    let wb_rels = package.relationships(&wb_path);
    let theme = Theme::read(
        &package,
        related(&wb_rels, "theme").unwrap_or("xl/theme/theme1.xml"),
    );
    let shared_strings = read_shared_strings(
        &package,
        related(&wb_rels, "sharedStrings").unwrap_or("xl/sharedStrings.xml"),
    );
    let styles = WorkbookStyles::read(
        &package,
        related(&wb_rels, "styles").unwrap_or("xl/styles.xml"),
        &theme,
    );

    let metadata = ooxml_metadata(&package);
    let doc_title = metadata
        .iter()
        .find(|(k, _)| *k == MetadataKey::Title)
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let language = metadata
        .iter()
        .find(|(k, _)| *k == MetadataKey::Language)
        .map(|(_, v)| v.as_str());

    let sheet_nodes: Vec<Node<'_>> = wb_root
        .child("sheets")
        .into_iter()
        .flat_map(Node::elements)
        .filter(|n| n.matches("sheet"))
        .take(MAX_SHEETS)
        .collect();

    let mut chapters = Vec::new();
    let mut toc = Vec::new();

    for (idx, sheet_node) in sheet_nodes.into_iter().enumerate() {
        let state = attr_local(sheet_node, "state").unwrap_or("visible");
        if state == "hidden" || state == "veryHidden" {
            continue;
        }
        let name = attr_local(sheet_node, "name").unwrap_or("Sheet");
        let Some(rid) = attr_local(sheet_node, "id") else {
            continue;
        };
        let Some(rel) = wb_rels.get(rid) else {
            continue;
        };
        let Some(sheet_doc) = package.xml(&rel.target) else {
            continue;
        };
        let Some(sheet_root) = sheet_doc.root() else {
            continue;
        };
        let sheet_rels = package.relationships(&rel.target);
        let chapter_path = format!("sheets/sheet{idx}.xhtml");
        let (body_html, page_css) = render_sheet(
            sheet_root,
            name,
            &sheet_rels,
            &shared_strings,
            &styles,
            date_1904,
        );
        let mut source = HtmlSource::xhtml(
            markup::document(
                if doc_title.is_empty() {
                    name
                } else {
                    doc_title
                },
                language,
                "",
                &body_html,
            ),
            chapter_path.clone(),
        );
        source.css.push(BASE_CSS.to_owned());
        source.css.push(page_css);
        source.page = PageSizing::Document;
        chapters.push(Chapter::new(source));
        toc.push(TocEntry::new(name, format!("/{chapter_path}")));
    }

    if chapters.is_empty() {
        return Err(ReflowError::Corrupt("the workbook has no readable sheets"));
    }

    let mut builder = Book::builder(DocumentFormat::Xlsx)
        .chapters(chapters)
        .resources(Arc::clone(&package.archive))
        .toc(toc);
    for (key, value) in metadata {
        builder = builder.metadata(key, value);
    }
    Ok(Arc::new(builder.build(options)))
}

// ---------------------------------------------------------------------------
// Shared Strings & Styles
// ---------------------------------------------------------------------------

fn read_shared_strings(package: &Package, path: &str) -> Vec<String> {
    let Some(doc) = package.xml(path) else {
        return Vec::new();
    };
    let Some(root) = doc.root() else {
        return Vec::new();
    };
    root.elements()
        .filter(|n| n.matches("si"))
        .take(MAX_CELLS)
        .map(extract_si_text)
        .collect()
}

fn extract_si_text(node: Node<'_>) -> String {
    let mut out = String::new();
    for child in node.elements() {
        if child.matches("t") {
            out.push_str(&child.text());
        } else if child.matches("r")
            && let Some(t) = child.child("t")
        {
            out.push_str(&t.text());
        }
    }
    out
}

#[derive(Debug, Clone, Default)]
struct FontDef {
    name: Option<String>,
    size_pt: Option<f32>,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    color: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct BorderDef {
    top: Option<String>,
    bottom: Option<String>,
    left: Option<String>,
    right: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct CellXf {
    num_fmt_id: u32,
    font_id: usize,
    fill_id: usize,
    border_id: usize,
    align_h: Option<&'static str>,
    align_v: Option<&'static str>,
    wrap_text: bool,
}

#[derive(Debug, Default)]
struct WorkbookStyles {
    num_fmts: HashMap<u32, String>,
    fonts: Vec<FontDef>,
    fills: Vec<Option<String>>,
    borders: Vec<BorderDef>,
    xfs: Vec<CellXf>,
}

impl WorkbookStyles {
    fn read(package: &Package, path: &str, theme: &Theme) -> Self {
        let mut out = Self::default();
        let Some(doc) = package.xml(path) else {
            return out;
        };
        let Some(root) = doc.root() else {
            return out;
        };

        if let Some(fmts) = root.child("numFmts") {
            for node in fmts.elements().filter(|n| n.matches("numFmt")) {
                if let (Some(id), Some(code)) = (
                    attr_local(node, "numFmtId").and_then(|v| v.parse::<u32>().ok()),
                    attr_local(node, "formatCode"),
                ) {
                    out.num_fmts.insert(id, code.to_owned());
                }
            }
        }

        if let Some(fonts) = root.child("fonts") {
            for node in fonts.elements().filter(|n| n.matches("font")) {
                let name = node
                    .child("name")
                    .and_then(|n| attr_local(n, "val"))
                    .map(str::to_owned);
                let size_pt = node
                    .child("sz")
                    .and_then(|n| attr_local(n, "val"))
                    .and_then(|v| v.parse::<f32>().ok())
                    .filter(|&v| v > 0.0);
                let color = node.child("color").and_then(|c| xl_color(c, theme));
                out.fonts.push(FontDef {
                    name,
                    size_pt,
                    bold: node.child("b").is_some(),
                    italic: node.child("i").is_some(),
                    underline: node.child("u").is_some(),
                    strike: node.child("strike").is_some(),
                    color,
                });
            }
        }

        if let Some(fills) = root.child("fills") {
            for node in fills.elements().filter(|n| n.matches("fill")) {
                let bg = node
                    .child("patternFill")
                    .filter(|p| attr_local(*p, "patternType") == Some("solid"))
                    .and_then(|p| p.child("fgColor"))
                    .and_then(|c| xl_color(c, theme));
                out.fills.push(bg);
            }
        }

        if let Some(borders) = root.child("borders") {
            for node in borders.elements().filter(|n| n.matches("border")) {
                out.borders.push(BorderDef {
                    top: node.child("top").and_then(|s| xl_border_side(s, theme)),
                    bottom: node.child("bottom").and_then(|s| xl_border_side(s, theme)),
                    left: node.child("left").and_then(|s| xl_border_side(s, theme)),
                    right: node.child("right").and_then(|s| xl_border_side(s, theme)),
                });
            }
        }

        if let Some(xfs) = root.child("cellXfs") {
            for node in xfs.elements().filter(|n| n.matches("xf")) {
                let num_fmt_id = attr_local(node, "numFmtId")
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(0);
                let font_id = attr_local(node, "fontId")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                let fill_id = attr_local(node, "fillId")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                let border_id = attr_local(node, "borderId")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                let align = node.child("alignment");
                let align_h =
                    align
                        .and_then(|a| attr_local(a, "horizontal"))
                        .and_then(|h| match h {
                            "left" => Some("left"),
                            "center" | "centerContinuous" => Some("center"),
                            "right" => Some("right"),
                            "justify" => Some("justify"),
                            _ => None,
                        });
                let align_v = align
                    .and_then(|a| attr_local(a, "vertical"))
                    .and_then(|v| match v {
                        "top" => Some("top"),
                        "center" => Some("middle"),
                        "bottom" => Some("bottom"),
                        _ => None,
                    });
                let wrap_text = align
                    .and_then(|a| attr_local(a, "wrapText"))
                    .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
                out.xfs.push(CellXf {
                    num_fmt_id,
                    font_id,
                    fill_id,
                    border_id,
                    align_h,
                    align_v,
                    wrap_text,
                });
            }
        }
        out
    }

    fn format_code(&self, num_fmt_id: u32) -> &str {
        if let Some(custom) = self.num_fmts.get(&num_fmt_id) {
            return custom;
        }
        builtin_num_fmt(num_fmt_id)
    }

    fn cell_css(&self, style_idx: Option<usize>, is_number: bool) -> Css {
        let mut css = Css::default();
        let Some(xf) = style_idx.and_then(|idx| self.xfs.get(idx)) else {
            if is_number {
                css.set("text-align", "right");
            }
            return css;
        };
        if let Some(font) = self.fonts.get(xf.font_id) {
            if let Some(name) = &font.name {
                css.set("font-family", font_family(name));
            }
            if let Some(size) = font.size_pt {
                css.set("font-size", Pt(size));
            }
            if font.bold {
                css.set("font-weight", "bold");
            }
            if font.italic {
                css.set("font-style", "italic");
            }
            if font.underline && font.strike {
                css.set("text-decoration-line", "underline line-through");
            } else if font.underline {
                css.set("text-decoration-line", "underline");
            } else if font.strike {
                css.set("text-decoration-line", "line-through");
            }
            if let Some(color) = &font.color {
                css.set("color", color);
            }
        }
        if let Some(Some(bg)) = self.fills.get(xf.fill_id) {
            css.set("background-color", bg);
        }
        if let Some(border) = self.borders.get(xf.border_id) {
            if let Some(s) = &border.top {
                css.set("border-top", s);
            }
            if let Some(s) = &border.bottom {
                css.set("border-bottom", s);
            }
            if let Some(s) = &border.left {
                css.set("border-left", s);
            }
            if let Some(s) = &border.right {
                css.set("border-right", s);
            }
        }
        if let Some(h) = xf.align_h {
            css.set("text-align", h);
        } else if is_number {
            css.set("text-align", "right");
        }
        if let Some(v) = xf.align_v {
            css.set("vertical-align", v);
        }
        if xf.wrap_text {
            css.set("white-space", "pre-wrap");
        }
        css
    }
}

fn xl_color(node: Node<'_>, theme: &Theme) -> Option<String> {
    if let Some(rgb) = attr_local(node, "rgb").and_then(parse_hex_rgb) {
        return Some(format_rgb(rgb));
    }
    if let Some(idx) = attr_local(node, "theme").and_then(|v| v.parse::<usize>().ok()) {
        const SLOTS: [&str; 12] = [
            "lt1", "dk1", "lt2", "dk2", "accent1", "accent2", "accent3", "accent4", "accent5",
            "accent6", "hlink", "folHlink",
        ];
        let mut rgb = SLOTS.get(idx).and_then(|slot| theme.color(slot))?;
        if let Some(tint) = attr_local(node, "tint").and_then(|v| v.parse::<f32>().ok()) {
            if tint > 0.0 {
                rgb = apply_tint(rgb, 1.0 - tint);
            } else if tint < 0.0 {
                rgb = apply_shade(rgb, 1.0 + tint);
            }
        }
        return Some(format_rgb(rgb));
    }
    None
}

fn xl_border_side(node: Node<'_>, theme: &Theme) -> Option<String> {
    let style = attr_local(node, "style")?;
    if style == "none" {
        return None;
    }
    let (width, line) = match style {
        "thin" | "hair" => (0.5, "solid"),
        "medium" => (1.25, "solid"),
        "thick" => (2.0, "solid"),
        "double" => (1.5, "double"),
        "dotted" => (0.75, "dotted"),
        "dashed" | "mediumDashed" | "dashDot" | "dashDotDot" => (0.75, "dashed"),
        _ => (0.75, "solid"),
    };
    let color = node
        .child("color")
        .and_then(|c| xl_color(c, theme))
        .unwrap_or_else(|| "#000000".to_owned());
    Some(format!("{} {line} {color}", Pt(width)))
}

// ---------------------------------------------------------------------------
// Sheet Rendering
// ---------------------------------------------------------------------------

struct CellData {
    text: String,
    style: Option<usize>,
    is_number: bool,
    hyperlink: Option<String>,
}

fn render_sheet(
    root: Node<'_>,
    sheet_name: &str,
    rels: &Relationships,
    shared_strings: &[String],
    styles: &WorkbookStyles,
    date_1904: bool,
) -> (String, String) {
    // Parse hyperlinks keyed by `(row, col)`.
    let mut hyperlinks: HashMap<(usize, usize), String> = HashMap::new();
    if let Some(hl_list) = root.child("hyperlinks") {
        for hl in hl_list.elements().filter(|n| n.matches("hyperlink")) {
            let Some(coord) = attr_local(hl, "ref").and_then(parse_cell_ref) else {
                continue;
            };
            let target = attr_local(hl, "id")
                .and_then(|rid| rels.get(rid))
                .map(|rel| rel.target.clone())
                .or_else(|| attr_local(hl, "location").map(|loc| format!("#{loc}")));
            if let Some(url) = target {
                hyperlinks.insert(coord, url);
            }
        }
    }

    // Parse column widths and hidden columns (1-based `min..=max` -> 0-based).
    let mut col_widths: HashMap<usize, f32> = HashMap::new();
    let mut hidden_cols: HashSet<usize> = HashSet::new();
    if let Some(cols) = root.child("cols") {
        for col in cols.elements().filter(|n| n.matches("col")) {
            let min_c = attr_local(col, "min")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1)
                .saturating_sub(1);
            let max_c = attr_local(col, "max")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(min_c + 1)
                .saturating_sub(1)
                .min(MAX_COLS - 1);
            let is_hidden = attr_local(col, "hidden")
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
            let width_pt = attr_local(col, "width")
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|&w| w > 0.0)
                .map(|chars| (chars * 5.25).clamp(12.0, 600.0));
            for c in min_c..=max_c {
                if is_hidden {
                    hidden_cols.insert(c);
                } else if let Some(w) = width_pt {
                    col_widths.insert(c, w);
                }
            }
        }
    }

    // Parse merged cell regions.
    let mut merge_origins: HashMap<(usize, usize), (usize, usize)> = HashMap::new();
    let mut covered: HashSet<(usize, usize)> = HashSet::new();
    if let Some(merges) = root.child("mergeCells") {
        for mc in merges.elements().filter(|n| n.matches("mergeCell")) {
            let Some(range) = attr_local(mc, "ref") else {
                continue;
            };
            let Some((start_s, end_s)) = range.split_once(':') else {
                continue;
            };
            let (Some((r0, c0)), Some((r1, c1))) = (parse_cell_ref(start_s), parse_cell_ref(end_s))
            else {
                continue;
            };
            if r1 < r0 || c1 < c0 || r0 >= MAX_ROWS || c0 >= MAX_COLS {
                continue;
            }
            let r1 = r1.min(MAX_ROWS - 1);
            let c1 = c1.min(MAX_COLS - 1);
            let rowspan = r1 - r0 + 1;
            let colspan = c1 - c0 + 1;
            merge_origins.insert((r0, c0), (rowspan, colspan));
            for r in r0..=r1 {
                for c in c0..=c1 {
                    if (r, c) != (r0, c0) {
                        covered.insert((r, c));
                    }
                }
            }
        }
    }

    // Collect rows and cells from `<sheetData>`.
    let mut rows_map: Vec<(usize, Option<f32>, HashMap<usize, CellData>)> = Vec::new();
    let mut max_col = 0_usize;
    let mut total_cells = 0_usize;

    if let Some(data) = root.child("sheetData") {
        let mut next_row_idx = 0_usize;
        for row_node in data.elements().filter(|n| n.matches("row")) {
            let r_idx = attr_local(row_node, "r")
                .and_then(|v| v.parse::<usize>().ok())
                .and_then(|v| v.checked_sub(1))
                .unwrap_or(next_row_idx);
            next_row_idx = r_idx.saturating_add(1);
            if r_idx >= MAX_ROWS || total_cells >= MAX_CELLS {
                break;
            }
            let hidden = attr_local(row_node, "hidden")
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
            if hidden {
                continue;
            }
            let height = attr_local(row_node, "ht")
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|&h| h > 0.0);
            let mut row_cells = HashMap::new();
            let mut next_col = 0_usize;
            for c_node in row_node.elements().filter(|n| n.matches("c")) {
                let c_idx = attr_local(c_node, "r")
                    .and_then(parse_cell_ref)
                    .map_or(next_col, |(_, col)| col);
                next_col = c_idx.saturating_add(1);
                if c_idx >= MAX_COLS || hidden_cols.contains(&c_idx) {
                    continue;
                }
                let style_idx = attr_local(c_node, "s").and_then(|v| v.parse::<usize>().ok());
                let (text, is_number) =
                    read_cell_value(c_node, style_idx, shared_strings, styles, date_1904);
                let merge_span = merge_origins.get(&(r_idx, c_idx)).copied();
                if text.is_empty() && style_idx.is_none() && merge_span.is_none() {
                    continue;
                }
                let span_end = c_idx
                    .saturating_add(merge_span.map_or(1, |(_, cs)| cs))
                    .min(MAX_COLS);
                max_col = max_col.max(span_end);
                total_cells += 1;
                if total_cells > MAX_CELLS {
                    break;
                }
                row_cells.insert(
                    c_idx,
                    CellData {
                        text,
                        style: style_idx,
                        is_number,
                        hyperlink: hyperlinks.get(&(r_idx, c_idx)).cloned(),
                    },
                );
            }
            if !row_cells.is_empty() {
                rows_map.push((r_idx, height, row_cells));
            }
        }
    }

    let visible_cols: Vec<usize> = (0..max_col).filter(|c| !hidden_cols.contains(c)).collect();

    let mut html = String::new();
    html.push_str("<h2 class=\"sheet-title\">");
    push_text(&mut html, sheet_name);
    html.push_str("</h2>");

    if rows_map.is_empty() || visible_cols.is_empty() {
        html.push_str("<p>(empty sheet)</p>");
    } else {
        html.push_str("<table class=\"sheet\"><colgroup>");
        for &c in &visible_cols {
            let w = col_widths.get(&c).copied().unwrap_or(54.0);
            let _ = write!(html, "<col style=\"width:{};\"/>", Pt(w));
        }
        html.push_str("</colgroup><tbody>");

        for (r_idx, height, row_cells) in rows_map {
            if let Some(h) = height {
                let _ = write!(html, "<tr style=\"height:{};\">", Pt(h));
            } else {
                html.push_str("<tr>");
            }
            for &c in &visible_cols {
                if covered.contains(&(r_idx, c)) {
                    continue;
                }
                let cell = row_cells.get(&c);
                let css = match cell {
                    Some(cd) => styles.cell_css(cd.style, cd.is_number),
                    None => Css::default(),
                };
                html.push_str("<td");
                if let Some(&(rowspan, colspan)) = merge_origins.get(&(r_idx, c)) {
                    if colspan > 1 {
                        let _ = write!(html, " colspan=\"{colspan}\"");
                    }
                    if rowspan > 1 {
                        let _ = write!(html, " rowspan=\"{rowspan}\"");
                    }
                }
                html.push_str(&css.attribute());
                html.push('>');
                if let Some(cd) = cell {
                    if let Some(href) = &cd.hyperlink {
                        let _ = write!(html, "<a href=\"{}\">", escape_attribute(href));
                        push_text(&mut html, &cd.text);
                        html.push_str("</a>");
                    } else {
                        push_text(&mut html, &cd.text);
                    }
                }
                html.push_str("</td>");
            }
            html.push_str("</tr>");
        }
        html.push_str("</tbody></table>");
    }

    let landscape = root
        .child("pageSetup")
        .and_then(|p| attr_local(p, "orientation"))
        .map_or(visible_cols.len() > 6, |o| o == "landscape");
    let page_css = if landscape {
        "@page { size: 842pt 595pt; margin: 36pt; }".to_owned()
    } else {
        "@page { size: 595pt 842pt; margin: 36pt; }".to_owned()
    };

    (html, page_css)
}

fn read_cell_value(
    cell: Node<'_>,
    style_idx: Option<usize>,
    shared_strings: &[String],
    styles: &WorkbookStyles,
    date_1904: bool,
) -> (String, bool) {
    let kind = attr_local(cell, "t").unwrap_or("n");
    match kind {
        "s" => {
            let idx = cell
                .child("v")
                .and_then(|v| v.text().trim().parse::<usize>().ok());
            let text = idx
                .and_then(|i| shared_strings.get(i))
                .cloned()
                .unwrap_or_default();
            (text, false)
        }
        "inlineStr" => {
            let text = cell.child("is").map(extract_si_text).unwrap_or_default();
            (text, false)
        }
        "str" | "e" => (cell.child("v").map(Node::text).unwrap_or_default(), false),
        "b" => {
            let raw = cell.child("v").map(Node::text).unwrap_or_default();
            let text = if raw.trim() == "1" { "TRUE" } else { "FALSE" };
            (text.to_owned(), false)
        }
        _ => {
            let raw = cell.child("v").map(Node::text).unwrap_or_default();
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return (String::new(), false);
            }
            let Ok(num) = trimmed.parse::<f64>() else {
                return (trimmed.to_owned(), false);
            };
            let fmt_id = style_idx
                .and_then(|i| styles.xfs.get(i))
                .map_or(0, |xf| xf.num_fmt_id);
            let code = styles.format_code(fmt_id);
            (format_excel_number(num, code, date_1904), true)
        }
    }
}

/// Parses an Excel cell reference like `A1` or `AB42` into 0-based `(row, col)`.
fn parse_cell_ref(text: &str) -> Option<(usize, usize)> {
    let bytes = text.trim().as_bytes();
    let split = bytes.iter().position(u8::is_ascii_digit)?;
    if split == 0 {
        return None;
    }
    let mut col = 0_usize;
    for &b in &bytes[..split] {
        let d = match b {
            b'A'..=b'Z' => usize::from(b - b'A') + 1,
            b'a'..=b'z' => usize::from(b - b'a') + 1,
            _ => return None,
        };
        col = col.checked_mul(26)?.checked_add(d)?;
    }
    let row: usize = std::str::from_utf8(&bytes[split..]).ok()?.parse().ok()?;
    Some((row.checked_sub(1)?, col.checked_sub(1)?))
}

// ---------------------------------------------------------------------------
// Excel Number & Date Formatting
// ---------------------------------------------------------------------------

fn builtin_num_fmt(id: u32) -> &'static str {
    match id {
        1 => "0",
        2 => "0.00",
        3 => "#,##0",
        4 => "#,##0.00",
        9 => "0%",
        10 => "0.00%",
        11 => "0.00E+00",
        14 => "yyyy-mm-dd",
        15 => "d-mmm-yy",
        16 => "d-mmm",
        17 => "mmm-yy",
        18 => "h:mm AM/PM",
        19 => "h:mm:ss AM/PM",
        20 => "h:mm",
        21 => "h:mm:ss",
        22 => "yyyy-mm-dd h:mm",
        37 | 38 => "#,##0;(#,##0)",
        39 | 40 => "#,##0.00;(#,##0.00)",
        45 => "mm:ss",
        46 => "[h]:mm:ss",
        47 => "mm:ss.0",
        48 => "##0.0E+0",
        _ => "General",
    }
}

fn format_excel_number(value: f64, format: &str, date_1904: bool) -> String {
    if !value.is_finite() {
        return String::new();
    }
    // Select section for positive;negative;zero.
    let sections: Vec<&str> = format.split(';').collect();
    let (section, abs_val, neg_sign) = if value < 0.0 && sections.len() >= 2 {
        (sections[1], -value, false)
    } else if value == 0.0 && sections.len() >= 3 {
        (sections[2], 0.0, false)
    } else {
        (sections[0], value.abs(), value < 0.0)
    };
    let clean = strip_format_noise(section);
    if clean.is_empty() || clean.eq_ignore_ascii_case("general") || clean == "@" {
        return format_general(value);
    }
    if is_date_time_format(&clean) {
        return format_date_time(value, &clean, date_1904);
    }

    let is_percent = clean.contains('%');
    let scaled = if is_percent { abs_val * 100.0 } else { abs_val };
    let has_commas = clean.contains(',');
    let decimals = clean
        .split_once('.')
        .map(|(_, frac)| {
            frac.chars()
                .take_while(|c| matches!(c, '0' | '#' | '?'))
                .count()
        })
        .unwrap_or(0)
        .min(12);

    let currency = ["$", "€", "£", "¥", "₩"]
        .into_iter()
        .find(|sym| section.contains(sym));

    let body = if clean.contains('E') || clean.contains('e') {
        format!("{scaled:.decimals$E}")
    } else {
        let formatted = format!("{scaled:.decimals$}");
        if has_commas {
            insert_thousands_commas(&formatted)
        } else {
            formatted
        }
    };

    let mut out = String::new();
    let wrapped_parens = section.contains('(') && section.contains(')');
    if wrapped_parens {
        out.push('(');
    } else if neg_sign {
        out.push('-');
    }
    if let Some(sym) = currency {
        out.push_str(sym);
    }
    out.push_str(&body);
    if is_percent {
        out.push('%');
    }
    if wrapped_parens {
        out.push(')');
    }
    out
}

fn format_general(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{:.0}", value)
    } else {
        let s = format!("{value:.10}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

fn strip_format_noise(section: &str) -> String {
    let mut out = String::with_capacity(section.len());
    let mut chars = section.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                for inner in chars.by_ref() {
                    if inner == '"' {
                        break;
                    }
                }
            }
            '[' => {
                for inner in chars.by_ref() {
                    if inner == ']' {
                        break;
                    }
                }
            }
            '\\' | '_' | '*' => {
                let _ = chars.next();
            }
            _ => out.push(c),
        }
    }
    out.trim().to_owned()
}

fn is_date_time_format(clean: &str) -> bool {
    let lower = clean.to_ascii_lowercase();
    (lower.contains('y') || lower.contains('d') || lower.contains('h') || lower.contains('s'))
        && !lower.contains("e+")
        && !lower.contains("e-")
}

fn format_date_time(serial: f64, pattern: &str, date_1904: bool) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (year, month, day, hour, minute, second) = excel_serial_to_datetime(serial, date_1904);
    let lower = pattern.to_ascii_lowercase();
    let has_date = lower.contains('y') || lower.contains('d');
    let has_time = lower.contains('h') || lower.contains('s');
    let use_ampm = lower.contains("am/pm");

    let date_part = if has_date {
        if lower.contains("mmm") {
            let mon = MONTHS.get(month.saturating_sub(1) as usize).unwrap_or(&"");
            if lower.contains("yyyy") {
                format!("{day}-{mon}-{year:04}")
            } else if lower.contains('d') {
                format!("{day}-{mon}-{:02}", year.rem_euclid(100))
            } else {
                format!("{mon}-{:02}", year.rem_euclid(100))
            }
        } else {
            format!("{year:04}-{month:02}-{day:02}")
        }
    } else {
        String::new()
    };

    let time_part = if has_time {
        if use_ampm {
            let suffix = if hour >= 12 { "PM" } else { "AM" };
            let h12 = match hour % 12 {
                0 => 12,
                h => h,
            };
            if lower.contains('s') {
                format!("{h12}:{minute:02}:{second:02} {suffix}")
            } else {
                format!("{h12}:{minute:02} {suffix}")
            }
        } else if lower.contains('s') {
            format!("{hour:02}:{minute:02}:{second:02}")
        } else {
            format!("{hour:02}:{minute:02}")
        }
    } else {
        String::new()
    };

    match (date_part.is_empty(), time_part.is_empty()) {
        (false, false) => format!("{date_part} {time_part}"),
        (false, true) => date_part,
        (true, false) => time_part,
        (true, true) => format_general(serial),
    }
}

fn insert_thousands_commas(number: &str) -> String {
    let (int_part, frac_part) = match number.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (number, None),
    };
    let mut out = String::with_capacity(number.len() + int_part.len() / 3);
    let len = int_part.len();
    for (idx, c) in int_part.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if let Some(f) = frac_part {
        out.push('.');
        out.push_str(f);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::super::package::testing::zip;
    use super::*;

    #[test]
    fn cell_refs_and_excel_formats_work() {
        assert_eq!(parse_cell_ref("A1"), Some((0, 0)));
        assert_eq!(parse_cell_ref("AB10"), Some((9, 27)));
        assert_eq!(parse_cell_ref("12"), None);
        assert_eq!(format_excel_number(1234.5, "#,##0.00", false), "1,234.50");
        assert_eq!(format_excel_number(0.256, "0.0%", false), "25.6%");
        assert_eq!(
            format_excel_number(45_306.0, "yyyy-mm-dd", false),
            "2024-01-15"
        );
    }

    #[test]
    fn xlsx_opens_sheets_with_merges_shared_strings_and_hidden_rows() {
        let rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
        </Relationships>"#;
        let wb_rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
            <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/>
            <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
        </Relationships>"#;
        let wb = br#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
            <sheets><sheet name="Sales" sheetId="1" r:id="rId1"/></sheets>
        </workbook>"#;
        let sst = br#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><si><t>Total</t></si></sst>"#;
        let styles = br#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
            <fonts><font><b/></font></fonts>
            <fills><fill><patternFill patternType="none"/></fill></fills>
            <borders><border/></borders>
            <cellXfs><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/><xf numFmtId="4" fontId="0" fillId="0" borderId="0"/></cellXfs>
        </styleSheet>"#;
        let sheet =
            br#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
            <cols><col min="1" max="2" width="14"/></cols>
            <sheetData>
              <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" s="1"><v>1500.5</v></c></row>
              <row r="2" hidden="1"><c r="A2" t="inlineStr"><is><t>Secret</t></is></c></row>
            </sheetData>
            <mergeCells><mergeCell ref="A1:A1"/></mergeCells>
        </worksheet>"#;

        let file = zip(&[
            ("_rels/.rels", rels),
            ("xl/_rels/workbook.xml.rels", wb_rels),
            ("xl/workbook.xml", wb),
            ("xl/sharedStrings.xml", sst),
            ("xl/styles.xml", styles),
            ("xl/worksheets/sheet1.xml", sheet),
        ]);
        let doc = open(file, &OpenOptions::default()).expect("opens XLSX");
        assert_eq!(doc.format(), DocumentFormat::Xlsx);
        assert_eq!(doc.outline()[0].title, "Sales");
    }
}
