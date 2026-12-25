//! `OpenDocument` Spreadsheet (`ODS`, OASIS ODF 1.2 / 1.3).

use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_core::xml::Node;
use rupdf_display::{MetadataKey, PagedDocument};

use super::super::markup::{self, Pt, push_text, squeeze};
use super::super::package::Package;
use super::odt::{OdfStyles, StylePart};
use super::{
    MAX_CELLS, MAX_COLS, MAX_REPEATS, MAX_ROWS, MAX_SHEETS, attr_local, check_manifest_encryption,
    odf_metadata,
};
use crate::html::{Book, Chapter, HtmlSource, PageSizing, TocEntry};
use crate::{OpenOptions, ReflowError};

/// Base style sheet for `ODS` spreadsheet chapters.
const BASE_CSS: &str = "body { font-family: sans-serif; font-size: 9.5pt; margin: 0; }
h2.sheet-title { font-size: 12pt; margin: 0 0 6pt 0; break-after: avoid; }
table.sheet { border-collapse: collapse; table-layout: fixed; }
table.sheet td { border: 0.5pt solid #d0d0d0; padding: 2pt 4pt; vertical-align: bottom; overflow: hidden; }";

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

    let mut chapters = Vec::new();
    let mut toc = Vec::new();

    for (idx, table) in spreadsheet
        .elements()
        .filter(|n| n.matches("table"))
        .take(MAX_SHEETS)
        .enumerate()
    {
        let name = attr_local(table, "name").unwrap_or("Sheet");
        let chapter_path = format!("sheets/sheet{idx}.xhtml");
        let (body_html, col_count) = render_ods_sheet(table, name, &styles);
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

#[derive(Clone)]
struct RenderedCell {
    covered: bool,
    text: String,
    style_attr: String,
    colspan: usize,
    rowspan: usize,
}

struct RenderedRow {
    height: Option<f32>,
    cells: Vec<RenderedCell>,
}

fn render_ods_sheet(table: Node<'_>, name: &str, styles: &OdfStyles) -> (String, usize) {
    // Collect column widths and hidden flags, bounded by MAX_COLS.
    let mut col_widths: Vec<Option<f32>> = Vec::new();
    let mut col_hidden: Vec<bool> = Vec::new();
    for col in table.elements().filter(|n| n.matches("table-column")) {
        let repeat = attr_local(col, "number-columns-repeated")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1)
            .min(MAX_COLS.saturating_sub(col_widths.len()));
        let hidden = matches!(attr_local(col, "visibility"), Some("collapse" | "filter"));
        let width = attr_local(col, "style-name").and_then(|s| styles.column_width(s));
        for _ in 0..repeat {
            col_widths.push(width);
            col_hidden.push(hidden);
        }
        if col_widths.len() >= MAX_COLS {
            break;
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
        if matches!(attr_local(row, "visibility"), Some("collapse" | "filter")) {
            return;
        }
        let repeat = attr_local(row, "number-rows-repeated")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1);
        let row_height = attr_local(row, "style-name").and_then(|s| styles.row_height(s));

        let parsed = parse_ods_row(row, styles, &col_hidden);
        if parsed.is_empty() {
            // Defer empty rows so trailing padding (e.g. 1,048,576 empty rows) is never emitted.
            pending_empty_rows = pending_empty_rows
                .saturating_add(repeat.min(MAX_REPEATS))
                .min(MAX_REPEATS);
            return;
        }

        // Flush a bounded number of intermediate empty rows before a populated row.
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

    for child in table.elements() {
        if child.matches("table-row") {
            visit_row(child);
        } else if child.matches("table-header-rows") || child.matches("table-rows") {
            for row in child.elements().filter(|n| n.matches("table-row")) {
                visit_row(row);
            }
        }
    }

    let mut html = String::new();
    html.push_str("<h2 class=\"sheet-title\">");
    push_text(&mut html, name);
    html.push_str("</h2>");

    if rows.is_empty() || max_cols == 0 {
        html.push_str("<p>(empty sheet)</p>");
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
            push_text(&mut html, &cell.text);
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

    (html, max_cols)
}

/// Parses one ODS row, dropping trailing empty cells and skipping hidden columns.
fn parse_ods_row(row: Node<'_>, styles: &OdfStyles, col_hidden: &[bool]) -> Vec<RenderedCell> {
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
                        text: String::new(),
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

        let (text, is_number) = extract_ods_cell_text(node);
        let style_name = attr_local(node, "style-name");
        let colspan = attr_local(node, "number-columns-spanned")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, MAX_COLS);
        let rowspan = attr_local(node, "number-rows-spanned")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, MAX_ROWS);
        let is_empty = text.is_empty() && colspan == 1 && rowspan == 1;

        // Avoid blowing up when trailing empty cells have repeat="1024" or "16384".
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
                text: text.clone(),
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

fn extract_ods_cell_text(cell: Node<'_>) -> (String, bool) {
    let val_type = attr_local(cell, "value-type").unwrap_or("string");
    let is_number = matches!(val_type, "float" | "currency" | "percentage");

    let paragraphs: Vec<String> = cell
        .elements()
        .filter(|n| n.matches("p"))
        .map(|p| squeeze(&p.text()))
        .filter(|s| !s.is_empty())
        .collect();
    if !paragraphs.is_empty() {
        return (paragraphs.join("\n"), is_number);
    }

    let fallback = match val_type {
        "float" => attr_local(cell, "value").map(str::to_owned),
        "currency" => attr_local(cell, "value").map(|v| match attr_local(cell, "currency") {
            Some(cur) => format!("{cur} {v}"),
            None => v.to_owned(),
        }),
        "percentage" => attr_local(cell, "value")
            .and_then(|v| v.parse::<f64>().ok())
            .map(|v| format!("{:.1}%", v * 100.0)),
        "date" => attr_local(cell, "date-value").map(str::to_owned),
        "time" => attr_local(cell, "time-value").map(str::to_owned),
        "boolean" => attr_local(cell, "boolean-value").map(|b| {
            if b.eq_ignore_ascii_case("true") {
                "TRUE".to_owned()
            } else {
                "FALSE".to_owned()
            }
        }),
        _ => attr_local(cell, "string-value").map(str::to_owned),
    };
    (fallback.unwrap_or_default(), is_number)
}

#[cfg(test)]
mod tests {
    use super::super::super::package::testing::zip;
    use super::*;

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
}
