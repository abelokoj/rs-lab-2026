//! `OpenDocument` Spreadsheet (`ODS`, OASIS ODF 1.2 / 1.3).

use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_core::archive::normalize_name;
use rupdf_core::xml::{Node, NodeKind, escape_attribute};
use rupdf_display::{MetadataKey, PagedDocument};

use super::super::markup::{self, Css, Pt, address, identifier, length, push_text, squeeze};
use super::super::package::Package;
use super::odt::{
    OdfStyles, StylePart, TextPos, currency_symbol, format_decimal, parse_odf_duration,
    render_odf_vector_svg,
};
use super::{
    MAX_CELLS, MAX_COLS, MAX_DEPTH, MAX_REPEATS, MAX_ROWS, MAX_SHEETS, attr_local,
    check_manifest_encryption, odf_metadata,
};
use crate::html::{Book, Chapter, HtmlSource, PageSizing, TocEntry};
use crate::{OpenOptions, ReflowError};

/// Most whitespace characters expanded by a single `<text:s text:c="..."/>`.
const MAX_SPACES: usize = 256;

/// Base style sheet for `ODS` spreadsheet chapters.
const BASE_CSS: &str = "body { font-family: sans-serif; font-size: 9.5pt; margin: 0; }
h2.sheet-title { font-size: 12pt; margin: 0 0 6pt 0; break-after: avoid; }
table.sheet { border-collapse: collapse; table-layout: fixed; }
table.sheet td { border: 0.5pt solid #d0d0d0; padding: 2pt 4pt; vertical-align: bottom; overflow: hidden; }
table.sheet td img, div.sheet-shapes img { max-width: 100%; display: block; }
div.sheet-shapes { margin: 6pt 0; }
div.ods-shape { position: relative; box-sizing: border-box; margin: 2pt 0; }";

/// Opens an `OpenDocument` spreadsheet (`.ods`) file.
///
/// Repeated trailing empty rows and columns (such as `LibreOffice`'s 1,048,576-row padding) are
/// trimmed, and all remaining repeat counts are strictly bounded.
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] if `META-INF/manifest.xml` marks the package as encrypted,
/// or [`ReflowError::Corrupt`] if `content.xml` or its `office:spreadsheet` body is missing.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let package = Package::open(data, options)?;
    check_manifest_encryption(&package)?;

    let content_doc = package
        .xml("content.xml")
        .ok_or(ReflowError::Corrupt("missing content.xml"))?;
    let content_root = content_doc
        .root()
        .ok_or(ReflowError::Corrupt("empty content.xml"))?;
    let styles_doc = package.xml("styles.xml");

    let mut styles = OdfStyles::default();
    if let Some(sroot) = styles_doc.as_ref().and_then(|d| d.root()) {
        styles.load_root(sroot);
    }
    styles.load_root(content_root);

    let spreadsheet = content_root
        .child("body")
        .and_then(|b| b.child("spreadsheet"))
        .ok_or(ReflowError::Corrupt(
            "missing office:spreadsheet in content.xml",
        ))?;

    let metadata = odf_metadata(&package);
    let doc_title = metadata
        .iter()
        .find(|(k, _)| *k == MetadataKey::Title)
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let language = metadata
        .iter()
        .find(|(k, _)| *k == MetadataKey::Language)
        .map(|(_, v)| v.as_str());

    let include_hidden = options.office.include_hidden;
    let mut chapters = Vec::new();
    let mut toc = Vec::new();

    for (idx, table) in spreadsheet
        .elements()
        .filter(|n| n.matches("table"))
        .take(MAX_SHEETS)
        .enumerate()
    {
        if !include_hidden && is_sheet_hidden(table, &styles) {
            continue;
        }
        let name = attr_local(table, "name").unwrap_or("Sheet");
        let chapter_path = format!("sheets/sheet{idx}.xhtml");
        let (body_html, col_count) =
            render_ods_sheet(table, name, &package, &styles, include_hidden);
        let page_css = if col_count > 6 {
            "@page { size: 842pt 595pt; margin: 36pt; }".to_owned()
        } else {
            "@page { size: 595pt 842pt; margin: 36pt; }".to_owned()
        };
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
        return Err(ReflowError::Corrupt(
            "the spreadsheet has no readable sheets",
        ));
    }

    let mut builder = Book::builder(DocumentFormat::Ods)
        .chapters(chapters)
        .resources(Arc::clone(&package.archive))
        .toc(toc);
    for (key, value) in metadata {
        builder = builder.metadata(key, value);
    }
    Ok(Arc::new(builder.build(options)))
}

fn is_sheet_hidden(table: Node<'_>, styles: &OdfStyles) -> bool {
    attr_local(table, "display") == Some("false")
        || matches!(attr_local(table, "visibility"), Some("collapse" | "filter"))
        || styles.is_table_hidden(attr_local(table, "style-name"))
}

#[derive(Clone)]
struct RenderedCell {
    covered: bool,
    html: String,
    style_attr: String,
    colspan: usize,
    rowspan: usize,
}

struct RenderedRow {
    height: Option<f32>,
    cells: Vec<RenderedCell>,
}

fn collect_sheet_columns(
    parent: Node<'_>,
    styles: &OdfStyles,
    include_hidden: bool,
    col_widths: &mut Vec<Option<f32>>,
    col_hidden: &mut Vec<bool>,
) {
    for child in parent.elements() {
        if col_widths.len() >= MAX_COLS {
            break;
        }
        if child.matches("table-column") {
            let repeat = attr_local(child, "number-columns-repeated")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1)
                .min(MAX_COLS.saturating_sub(col_widths.len()));
            let hidden = !include_hidden
                && matches!(attr_local(child, "visibility"), Some("collapse" | "filter"));
            let width = attr_local(child, "style-name").and_then(|s| styles.column_width(s));
            for _ in 0..repeat {
                col_widths.push(width);
                col_hidden.push(hidden);
            }
        } else if child.matches("table-column-group") || child.matches("table-header-columns") {
            collect_sheet_columns(child, styles, include_hidden, col_widths, col_hidden);
        }
    }
}

fn render_ods_sheet(
    table: Node<'_>,
    name: &str,
    package: &Package,
    styles: &OdfStyles,
    include_hidden: bool,
) -> (String, usize) {
    let mut col_widths: Vec<Option<f32>> = Vec::new();
    let mut col_hidden: Vec<bool> = Vec::new();
    collect_sheet_columns(
        table,
        styles,
        include_hidden,
        &mut col_widths,
        &mut col_hidden,
    );

    let mut shapes_html = String::new();
    if let Some(shapes_node) = table.child("shapes") {
        for child in shapes_node.elements() {
            render_ods_draw_node(child, package, styles, &mut shapes_html, 0);
        }
    }

    // Collect rows while trimming trailing empty rows and strictly bounding repeats.
    let mut rows: Vec<RenderedRow> = Vec::new();
    let mut pending_empty_rows: usize = 0;
    let mut total_cells: usize = 0;
    let mut max_cols: usize = 0;

    let mut visit_row = |row: Node<'_>| {
        if rows.len() >= MAX_ROWS || total_cells >= MAX_CELLS {
            return;
        }
        if !include_hidden && matches!(attr_local(row, "visibility"), Some("collapse" | "filter")) {
            return;
        }
        let repeat = attr_local(row, "number-rows-repeated")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1);
        let row_height = attr_local(row, "style-name").and_then(|s| styles.row_height(s));

        let parsed = parse_ods_row(row, package, styles, &col_hidden);
        if parsed.is_empty() {
            pending_empty_rows = pending_empty_rows
                .saturating_add(repeat.min(MAX_REPEATS))
                .min(MAX_REPEATS);
            return;
        }

        let gap = pending_empty_rows
            .min(64)
            .min(MAX_ROWS.saturating_sub(rows.len()));
        for _ in 0..gap {
            rows.push(RenderedRow {
                height: None,
                cells: Vec::new(),
            });
        }
        pending_empty_rows = 0;

        let effective_repeat = repeat
            .min(MAX_REPEATS)
            .min(MAX_ROWS.saturating_sub(rows.len()));
        let row_cols = parsed.len();
        max_cols = max_cols.max(row_cols);

        let per_row = row_cols.max(1);
        let budget = MAX_CELLS.saturating_sub(total_cells) / per_row;
        let count = effective_repeat.min(budget);
        if count == 0 {
            return;
        }
        total_cells = total_cells.saturating_add(count.saturating_mul(per_row));
        for _ in 1..count {
            rows.push(RenderedRow {
                height: row_height,
                cells: parsed.clone(),
            });
        }
        rows.push(RenderedRow {
            height: row_height,
            cells: parsed,
        });
    };

    visit_row_containers(table, &mut visit_row, 0);

    let mut html = String::new();
    html.push_str("<h2 class=\"sheet-title\">");
    push_text(&mut html, name);
    html.push_str("</h2>");

    if rows.is_empty() || max_cols == 0 {
        if shapes_html.is_empty() {
            html.push_str("<p>(empty sheet)</p>");
        } else {
            let _ = write!(html, "<div class=\"sheet-shapes\">{shapes_html}</div>");
        }
        return (html, 0);
    }

    html.push_str("<table class=\"sheet\"><colgroup>");
    let mut visible_col_idx = 0_usize;
    for col_i in 0..col_widths.len().max(max_cols) {
        if visible_col_idx >= max_cols {
            break;
        }
        if col_hidden.get(col_i).copied().unwrap_or(false) {
            continue;
        }
        let w = col_widths
            .get(col_i)
            .copied()
            .flatten()
            .unwrap_or(58.0)
            .clamp(12.0, 600.0);
        let _ = write!(html, "<col style=\"width:{};\"/>", Pt(w));
        visible_col_idx += 1;
    }
    while visible_col_idx < max_cols {
        html.push_str("<col style=\"width:58pt;\"/>");
        visible_col_idx += 1;
    }
    html.push_str("</colgroup><tbody>");

    for row in rows {
        if let Some(h) = row.height {
            let _ = write!(html, "<tr style=\"height:{};\">", Pt(h));
        } else {
            html.push_str("<tr>");
        }
        let mut emitted = 0_usize;
        for cell in row.cells {
            if cell.covered {
                emitted += 1;
                continue;
            }
            html.push_str("<td");
            if cell.colspan > 1 {
                let _ = write!(html, " colspan=\"{}\"", cell.colspan);
            }
            if cell.rowspan > 1 {
                let _ = write!(html, " rowspan=\"{}\"", cell.rowspan);
            }
            html.push_str(&cell.style_attr);
            html.push('>');
            html.push_str(&cell.html);
            html.push_str("</td>");
            emitted += cell.colspan;
        }
        while emitted < max_cols {
            html.push_str("<td></td>");
            emitted += 1;
        }
        html.push_str("</tr>");
    }
    html.push_str("</tbody></table>");

    if !shapes_html.is_empty() {
        let _ = write!(html, "<div class=\"sheet-shapes\">{shapes_html}</div>");
    }

    (html, max_cols)
}

fn visit_row_containers<'a>(
    container: Node<'a>,
    visit_row: &mut impl FnMut(Node<'a>),
    depth: usize,
) {
    if depth > MAX_DEPTH {
        return;
    }
    for child in container.elements() {
        match child.local_name() {
            "table-row" => visit_row(child),
            "table-header-rows" | "table-rows" | "table-row-group" => {
                visit_row_containers(child, visit_row, depth + 1);
            }
            _ => {}
        }
    }
}

/// Parses one `ODS` row, dropping trailing empty cells and skipping hidden columns.
fn parse_ods_row(
    row: Node<'_>,
    package: &Package,
    styles: &OdfStyles,
    col_hidden: &[bool],
) -> Vec<RenderedCell> {
    let mut cells: Vec<RenderedCell> = Vec::new();
    let mut raw_col = 0_usize;
    let mut last_non_empty = 0_usize;

    for node in row.elements() {
        if cells.len() >= MAX_COLS {
            break;
        }
        let is_covered = node.matches("covered-table-cell");
        if !is_covered && !node.matches("table-cell") {
            continue;
        }
        let repeat = attr_local(node, "number-columns-repeated")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1);

        if is_covered {
            let capped = repeat.min(MAX_COLS.saturating_sub(cells.len()));
            for _ in 0..capped {
                if !col_hidden.get(raw_col).copied().unwrap_or(false) {
                    cells.push(RenderedCell {
                        covered: true,
                        html: String::new(),
                        style_attr: String::new(),
                        colspan: 1,
                        rowspan: 1,
                    });
                    last_non_empty = cells.len();
                }
                raw_col += 1;
            }
            continue;
        }

        let style_name = attr_local(node, "style-name");
        let (cell_html, is_number) = render_ods_cell_content(node, package, styles, style_name);
        let colspan = attr_local(node, "number-columns-spanned")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, MAX_COLS);
        let rowspan = attr_local(node, "number-rows-spanned")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, MAX_ROWS);
        let is_empty = cell_html.is_empty() && colspan == 1 && rowspan == 1;

        let capped = if is_empty {
            repeat.min(MAX_COLS.saturating_sub(cells.len()))
        } else {
            repeat
                .min(MAX_REPEATS)
                .min(MAX_COLS.saturating_sub(cells.len()))
        };

        let mut css = styles.resolve_css("table-cell", style_name, StylePart::Cell);
        if is_number && !css.as_str().contains("text-align:") {
            css.set("text-align", "right");
        }
        let style_attr = css.attribute();

        for _ in 0..capped {
            if cells.len() >= MAX_COLS {
                break;
            }
            let hidden = col_hidden.get(raw_col).copied().unwrap_or(false);
            raw_col += colspan;
            if hidden {
                continue;
            }
            cells.push(RenderedCell {
                covered: false,
                html: cell_html.clone(),
                style_attr: style_attr.clone(),
                colspan,
                rowspan,
            });
            if !is_empty || !style_attr.is_empty() {
                last_non_empty = cells.len();
            }
        }
    }

    cells.truncate(last_non_empty);
    cells
}

fn render_ods_cell_content(
    cell: Node<'_>,
    package: &Package,
    styles: &OdfStyles,
    style_name: Option<&str>,
) -> (String, bool) {
    let val_type = attr_local(cell, "value-type").unwrap_or("string");
    let is_number = matches!(val_type, "float" | "currency" | "percentage");

    let mut media_html = String::new();
    let mut para_parts: Vec<String> = Vec::new();
    let mut plain_parts: Vec<String> = Vec::new();
    let mut has_rich_markup = false;

    for child in cell.elements() {
        match child.local_name() {
            "p" | "h" => {
                let mut p_html = String::new();
                render_ods_inlines(child, package, styles, &mut p_html, &mut has_rich_markup, 0);
                if !p_html.is_empty() {
                    para_parts.push(p_html);
                    plain_parts.push(squeeze(&child.text()));
                }
            }
            "frame" | "g" | "custom-shape" | "rect" | "ellipse" | "circle" | "path" | "polygon"
            | "polyline" | "connector" | "regular-polygon" => {
                render_ods_draw_node(child, package, styles, &mut media_html, 0);
            }
            "annotation" | "tracked-changes" => {}
            _ => {}
        }
    }

    let text_html = if !para_parts.is_empty() {
        let joined_plain = plain_parts.join("\n");
        let raw_attr = match val_type {
            "float" | "currency" | "percentage" => attr_local(cell, "value"),
            "date" => attr_local(cell, "date-value"),
            "time" => attr_local(cell, "time-value"),
            _ => None,
        };
        if !has_rich_markup
            && raw_attr.is_some_and(|raw| raw.trim() == joined_plain.trim())
            && let Some(formatted) = styles.format_data_value(style_name, val_type, cell)
        {
            let mut esc = String::new();
            push_text(&mut esc, &formatted);
            esc
        } else {
            para_parts.join("<br/>")
        }
    } else {
        let formatted = styles
            .format_data_value(style_name, val_type, cell)
            .or_else(|| default_cell_value_string(val_type, cell));
        let mut esc = String::new();
        if let Some(val) = formatted {
            push_text(&mut esc, &val);
        }
        esc
    };

    let mut out = text_html;
    if !media_html.is_empty() {
        out.push_str(&media_html);
    }
    (out, is_number)
}

fn default_cell_value_string(val_type: &str, cell: Node<'_>) -> Option<String> {
    match val_type {
        "float" => attr_local(cell, "value").map(str::to_owned),
        "currency" => {
            let raw = attr_local(cell, "value")?;
            let cur = attr_local(cell, "currency");
            if let Ok(num) = raw.parse::<f64>() {
                let sign = if num < 0.0 { "-" } else { "" };
                let digits = format_decimal(num.abs(), 2, 1, true);
                match cur {
                    Some(code) => {
                        let sym = currency_symbol(code);
                        if sym.is_empty() {
                            Some(format!("{sign}{code} {digits}"))
                        } else {
                            Some(format!("{sign}{sym}{digits}"))
                        }
                    }
                    None => Some(format!("{sign}{digits}")),
                }
            } else {
                Some(match cur {
                    Some(code) => format!("{code} {raw}"),
                    None => raw.to_owned(),
                })
            }
        }
        "percentage" => attr_local(cell, "value")
            .and_then(|v| v.parse::<f64>().ok())
            .map(|v| {
                let pct = v * 100.0;
                if (pct - pct.round()).abs() < 1e-6 {
                    format!("{:.0}%", pct.round())
                } else {
                    format!("{pct:.2}%")
                        .trim_end_matches('0')
                        .trim_end_matches('.')
                        .to_owned()
                        + "%"
                }
            }),
        "date" => attr_local(cell, "date-value").map(str::to_owned),
        "time" => {
            let raw = attr_local(cell, "time-value")?;
            if let Some((h, m, s)) = parse_odf_duration(raw) {
                Some(format!("{h:02}:{m:02}:{:02}", s.round() as u32))
            } else {
                Some(raw.to_owned())
            }
        }
        "boolean" => attr_local(cell, "boolean-value").map(|b| {
            if b.eq_ignore_ascii_case("true") {
                "TRUE".to_owned()
            } else {
                "FALSE".to_owned()
            }
        }),
        _ => attr_local(cell, "string-value").map(str::to_owned),
    }
}

fn render_ods_inlines(
    node: Node<'_>,
    package: &Package,
    styles: &OdfStyles,
    out: &mut String,
    has_rich_markup: &mut bool,
    depth: usize,
) {
    if depth > MAX_DEPTH {
        push_text(out, &node.text());
        return;
    }
    for child in node.children() {
        match child.kind() {
            NodeKind::Text | NodeKind::CData => {
                push_text(out, child.value().unwrap_or_default());
            }
            NodeKind::Element => match child.local_name() {
                "a" => {
                    *has_rich_markup = true;
                    let raw_href = attr_local(child, "href").unwrap_or("");
                    let rewritten;
                    let href = if let Some(fragment) = raw_href.strip_prefix('#') {
                        rewritten = format!("#{}", identifier("bm-", fragment));
                        rewritten.as_str()
                    } else {
                        raw_href
                    };
                    let _ = write!(out, "<a href=\"{}\">", escape_attribute(href));
                    render_ods_inlines(child, package, styles, out, has_rich_markup, depth + 1);
                    out.push_str("</a>");
                }
                "span" => {
                    let (mut css, pos) = styles.resolve_text_span(attr_local(child, "style-name"));
                    match pos {
                        TextPos::Super(scale) => {
                            *has_rich_markup = true;
                            if (scale - 0.75).abs() > 0.01 || !css.as_str().contains("font-size:") {
                                css.set("font-size", format!("{scale:.2}em"));
                            }
                            let _ = write!(out, "<sup{}>", css.attribute());
                            render_ods_inlines(
                                child,
                                package,
                                styles,
                                out,
                                has_rich_markup,
                                depth + 1,
                            );
                            out.push_str("</sup>");
                        }
                        TextPos::Sub(scale) => {
                            *has_rich_markup = true;
                            if (scale - 0.75).abs() > 0.01 || !css.as_str().contains("font-size:") {
                                css.set("font-size", format!("{scale:.2}em"));
                            }
                            let _ = write!(out, "<sub{}>", css.attribute());
                            render_ods_inlines(
                                child,
                                package,
                                styles,
                                out,
                                has_rich_markup,
                                depth + 1,
                            );
                            out.push_str("</sub>");
                        }
                        TextPos::Normal => {
                            if css.is_empty() {
                                render_ods_inlines(
                                    child,
                                    package,
                                    styles,
                                    out,
                                    has_rich_markup,
                                    depth + 1,
                                );
                            } else {
                                *has_rich_markup = true;
                                let _ = write!(out, "<span{}>", css.attribute());
                                render_ods_inlines(
                                    child,
                                    package,
                                    styles,
                                    out,
                                    has_rich_markup,
                                    depth + 1,
                                );
                                out.push_str("</span>");
                            }
                        }
                    }
                }
                "bookmark" | "bookmark-start" => {
                    if let Some(name) = attr_local(child, "name") {
                        *has_rich_markup = true;
                        let id = identifier("bm-", name);
                        let _ = write!(out, "<a id=\"{}\"></a>", escape_attribute(&id));
                    }
                }
                "annotation" | "annotation-end" | "bookmark-end" | "tracked-changes" => {}
                "frame" => {
                    *has_rich_markup = true;
                    render_ods_draw_node(child, package, styles, out, depth + 1);
                }
                "line-break" => {
                    *has_rich_markup = true;
                    out.push_str("<br/>");
                }
                "tab" => out.push_str("&#160;&#160;&#160;&#160;"),
                "s" => {
                    let count = attr_local(child, "c")
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(1)
                        .min(MAX_SPACES);
                    for _ in 0..count {
                        out.push_str("&#160;");
                    }
                }
                _ => render_ods_inlines(child, package, styles, out, has_rich_markup, depth + 1),
            },
            _ => {}
        }
    }
}

fn render_ods_draw_node(
    node: Node<'_>,
    package: &Package,
    styles: &OdfStyles,
    out: &mut String,
    depth: usize,
) {
    if depth > MAX_DEPTH {
        return;
    }
    match node.local_name() {
        "frame" => {
            let mut size_css = Css::default();
            if let Some(w) = attr_local(node, "width").and_then(length) {
                size_css.set("width", Pt(w));
            }
            if let Some(h) = attr_local(node, "height").and_then(length) {
                size_css.set("height", Pt(h));
            }
            if let Some(img) = node.child("image")
                && let Some(href) = attr_local(img, "href")
            {
                let path = normalize_name(href);
                if package.archive.contains(&path) {
                    let _ = write!(
                        out,
                        "<img src=\"{}\" alt=\"\"{}/>",
                        escape_attribute(&address(&path)),
                        size_css.attribute()
                    );
                    return;
                }
            }
            if let Some(tb) = node.child("text-box") {
                let mut has_rich = false;
                for p in tb.elements().filter(|n| n.matches("p") || n.matches("h")) {
                    out.push_str("<div>");
                    render_ods_inlines(p, package, styles, out, &mut has_rich, depth + 1);
                    out.push_str("</div>");
                }
            }
        }
        "g" => {
            for child in node.elements() {
                render_ods_draw_node(child, package, styles, out, depth + 1);
            }
        }
        "custom-shape" | "rect" | "ellipse" | "circle" | "path" | "polygon" | "polyline"
        | "connector" | "regular-polygon" => {
            if let Some(svg) = render_odf_vector_svg(node, styles) {
                let mut css = Css::default();
                if let Some(w) = attr_local(node, "width").and_then(length) {
                    css.set("width", Pt(w));
                }
                if let Some(h) = attr_local(node, "height").and_then(length) {
                    css.set("height", Pt(h));
                }
                let _ = write!(
                    out,
                    "<div class=\"ods-shape\"{}>{svg}</div>",
                    css.attribute()
                );
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use rupdf_display::{Event, LinkTarget, PageOptions};

    use super::super::super::package::testing::zip;
    use super::*;

    const TINY_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, b'I', b'D', b'A', b'T', 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ];

    fn test_options() -> OpenOptions {
        OpenOptions {
            fonts: Arc::new(rupdf_font::FontLibrary::bundled()),
            ..OpenOptions::default()
        }
    }

    #[test]
    fn ods_bounds_huge_repeats_and_skips_hidden_rows() {
        let content = br#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
            xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
            <office:body><office:spreadsheet>
              <table:table table:name="Budget">
                <table:table-column table:number-columns-repeated="16384"/>
                <table:table-row>
                  <table:table-cell office:value-type="string" table:number-columns-spanned="2"><text:p>Q1</text:p></table:table-cell>
                  <table:covered-table-cell/>
                  <table:table-cell table:number-columns-repeated="16382"/>
                </table:table-row>
                <table:table-row table:visibility="collapse">
                  <table:table-cell office:value-type="string"><text:p>Hidden</text:p></table:table-cell>
                </table:table-row>
                <table:table-row>
                  <table:table-cell office:value-type="string"><text:p>Rev</text:p></table:table-cell>
                  <table:table-cell office:value-type="currency" office:currency="USD" office:value="42.5"><text:p>$42.50</text:p></table:table-cell>
                </table:table-row>
                <table:table-row table:number-rows-repeated="1048576">
                  <table:table-cell table:number-columns-repeated="16384"/>
                </table:table-row>
              </table:table>
            </office:spreadsheet></office:body>
        </office:document-content>"#;
        let file = zip(&[
            (
                "mimetype",
                b"application/vnd.oasis.opendocument.spreadsheet",
            ),
            ("content.xml", content),
        ]);
        let doc = open(file, &OpenOptions::default()).expect("opens ODS");
        assert_eq!(doc.format(), DocumentFormat::Ods);
        assert_eq!(doc.outline()[0].title, "Budget");
    }

    #[test]
    fn ods_preserves_hyperlinks_images_data_styles_and_hidden_sheet_filtering() {
        let styles = br#"<office:document-styles xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
            xmlns:number="urn:oasis:names:tc:opendocument:xmlns:datastyle:1.0">
            <office:styles>
              <number:currency-style style:name="N101">
                <number:currency-symbol>EUR </number:currency-symbol>
                <number:number number:decimal-places="2" number:min-integer-digits="1" number:grouping="true"/>
              </number:currency-style>
              <number:percentage-style style:name="N102">
                <number:number number:decimal-places="1" number:min-integer-digits="1"/>
                <number:text>%</number:text>
              </number:percentage-style>
              <number:date-style style:name="N103">
                <number:year number:style="long"/>
                <number:text>/</number:text>
                <number:month number:style="long"/>
                <number:text>/</number:text>
                <number:day number:style="long"/>
              </number:date-style>
            </office:styles>
        </office:document-styles>"#;
        let content = br#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
            xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
            xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
            xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"
            xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0"
            xmlns:xlink="http://www.w3.org/1999/xlink">
            <office:automatic-styles>
              <style:style style:name="ceCur" style:family="table-cell" style:data-style-name="N101"/>
              <style:style style:name="cePct" style:family="table-cell" style:data-style-name="N102"/>
              <style:style style:name="ceDate" style:family="table-cell" style:data-style-name="N103"/>
              <style:style style:name="taHidden" style:family="table">
                <style:table-properties table:display="false"/>
              </style:style>
            </office:automatic-styles>
            <office:body><office:spreadsheet>
              <table:table table:name="Summary">
                <table:shapes>
                  <draw:frame svg:width="24pt" svg:height="24pt">
                    <draw:image xlink:href="Pictures/sheet.png"/>
                  </draw:frame>
                </table:shapes>
                <table:table-row>
                  <table:table-cell office:value-type="string">
                    <text:p><text:a xlink:href="https://example.org/report">ReportLink</text:a></text:p>
                  </table:table-cell>
                  <table:table-cell table:style-name="ceCur" office:value-type="currency" office:currency="EUR" office:value="1234.5"/>
                  <table:table-cell table:style-name="cePct" office:value-type="percentage" office:value="0.125"/>
                  <table:table-cell table:style-name="ceDate" office:value-type="date" office:date-value="2026-04-09"/>
                  <table:table-cell>
                    <draw:frame svg:width="18pt" svg:height="18pt">
                      <draw:image xlink:href="Pictures/cell.png"/>
                    </draw:frame>
                  </table:table-cell>
                </table:table-row>
                <table:table-row table:visibility="collapse">
                  <table:table-cell office:value-type="string"><text:p>CollapsedRowText</text:p></table:table-cell>
                </table:table-row>
              </table:table>
              <table:table table:name="HiddenSheet" table:style-name="taHidden">
                <table:table-row>
                  <table:table-cell office:value-type="string"><text:p>SecretSheet</text:p></table:table-cell>
                </table:table-row>
              </table:table>
            </office:spreadsheet></office:body>
        </office:document-content>"#;
        let file = zip(&[
            (
                "mimetype",
                b"application/vnd.oasis.opendocument.spreadsheet",
            ),
            ("styles.xml", styles),
            ("content.xml", content),
            ("Pictures/sheet.png", TINY_PNG),
            ("Pictures/cell.png", TINY_PNG),
        ]);

        let opts = test_options();
        let doc = open(Arc::clone(&file), &opts).expect("opens ODS");
        assert_eq!(doc.outline().len(), 1);
        assert_eq!(doc.outline()[0].title, "Summary");

        let list = doc
            .display_list(0, &PageOptions::default())
            .expect("page 0 display list");
        let mut text = String::new();
        let mut image_count = 0_usize;
        for event in list.events() {
            match event {
                Event::FillText { text: run, .. } => {
                    for span in &run.spans {
                        text.push_str(span.text());
                        text.push(' ');
                    }
                }
                Event::DrawImage { .. } => image_count += 1,
                _ => {}
            }
        }
        assert!(text.contains("EUR 1,234.50"), "currency format: {text}");
        assert!(text.contains("12.5%"), "pct format: {text}");
        assert!(text.contains("2026/04/09"), "date format: {text}");
        assert!(
            !text.contains("CollapsedRowText"),
            "hidden row leaked: {text}"
        );
        assert_eq!(
            image_count, 2,
            "expected both cell-anchored and table:shapes images"
        );

        let links = doc.links(0).expect("page 0 links");
        assert!(
            links.iter().any(
                |l| matches!(&l.target, LinkTarget::Uri(u) if u == "https://example.org/report")
            ),
            "expected cell hyperlink, got {links:?}"
        );

        let mut show_hidden = test_options();
        show_hidden.office.include_hidden = true;
        let doc_all = open(file, &show_hidden).expect("opens ODS with hidden items");
        assert_eq!(doc_all.outline().len(), 2);
        assert_eq!(doc_all.outline()[1].title, "HiddenSheet");
    }
}
