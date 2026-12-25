//! `OpenDocument` Spreadsheet (`.ods`, OASIS ODF 1.3) writer from extracted tables.

use std::fmt::Write as _;
use std::io::Write;

use rupdf_core::number::{format_real, format_real_f32 as num};
use rupdf_core::options::Options;
use rupdf_core::xml::{escape_attribute, escape_text};
use rupdf_display::DisplayList;
use rupdf_stext::StextOptions;

use super::common::{
    CellValue, NumberFormat, SheetTable, TableCollector, doc_language, doc_title, extract_page,
    modified_timestamp, parse_cell_value, take_semantic_stext,
};
use crate::pages::{Context, DocumentInfo, PageExtras, PageWriter};
use crate::{OutputError, Sink, ZipMethod, ZipWriter};

const ODS_MIME: &[u8] = b"application/vnd.oasis.opendocument.spreadsheet";

struct OdsWriter {
    stext: StextOptions,
    context: Context,
    info: DocumentInfo,
    detect_numbers: bool,
    one_sheet: bool,
    tables: TableCollector,
    zip: ZipWriter<Box<dyn Write + Send>>,
}

pub(super) fn writer(
    options: &mut Options,
    context: Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    let join_tables = options.take_bool("join-tables")?.unwrap_or(true);
    let detect_numbers = options.take_bool("detect-numbers")?.unwrap_or(true);
    let one_sheet = options.take_bool("one-sheet")?.unwrap_or(false);
    let stext = take_semantic_stext(options, true)?;
    let tolerance = stext.tuning.table_edge_tolerance;
    let mut zip = ZipWriter::new(sink.into_single()?);
    zip.add("mimetype", ODS_MIME, ZipMethod::Stored)?;
    Ok(Box::new(OdsWriter {
        stext,
        context,
        info: DocumentInfo::default(),
        detect_numbers,
        one_sheet,
        tables: TableCollector::new(join_tables, tolerance),
        zip,
    }))
}

impl PageWriter for OdsWriter {
    fn set_info(&mut self, info: &DocumentInfo) {
        self.info = info.clone();
    }

    fn page(&mut self, page: &DisplayList, _extras: &PageExtras) -> Result<(), OutputError> {
        let extracted = extract_page(page, &self.stext, &self.context)?;
        self.tables.push_page(&extracted);
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), OutputError> {
        let tables = self.tables.into_tables();
        let content = build_content_xml(&tables, self.detect_numbers, self.one_sheet);
        let meta = meta_xml(&self.info);
        self.zip
            .add("content.xml", content.as_bytes(), ZipMethod::Deflate)?;
        self.zip
            .add("styles.xml", STYLES_XML.as_bytes(), ZipMethod::Deflate)?;
        self.zip
            .add("meta.xml", meta.as_bytes(), ZipMethod::Deflate)?;
        self.zip.add(
            "META-INF/manifest.xml",
            MANIFEST_XML.as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip.finish()?;
        Ok(())
    }
}

fn build_content_xml(tables: &[SheetTable], detect_numbers: bool, one_sheet: bool) -> String {
    let mut col_styles: Vec<(String, f32)> = Vec::new();
    let mut body = String::new();

    if tables.is_empty() {
        body.push_str(
            "<table:table table:name=\"Sheet1\">\
             <table:table-column/><table:table-row><table:table-cell/></table:table-row>\
             </table:table>\n",
        );
    } else if one_sheet {
        body.push_str("<table:table table:name=\"Tables\">\n");
        let max_cols = tables
            .iter()
            .map(|t| t.col_widths_pt.len())
            .max()
            .unwrap_or(1);
        for _ in 0..max_cols {
            body.push_str("<table:table-column/>\n");
        }
        for (idx, table) in tables.iter().enumerate() {
            if idx > 0 {
                body.push_str("<table:table-row><table:table-cell/></table:table-row>\n");
            }
            write_table_rows(&mut body, table, detect_numbers, false);
        }
        body.push_str("</table:table>\n");
    } else {
        for (idx, table) in tables.iter().enumerate() {
            let name = format!("Table {}", idx + 1);
            let _ = writeln!(body, "<table:table table:name=\"{name}\">");
            for &width in &table.col_widths_pt {
                let style = format!("co{}", col_styles.len() + 1);
                col_styles.push((style.clone(), width.max(24.0)));
                let _ = writeln!(body, "<table:table-column table:style-name=\"{style}\"/>");
            }
            write_table_rows(&mut body, table, detect_numbers, true);
            body.push_str("</table:table>\n");
        }
    }

    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <office:document-content \
         xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" \
         xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" \
         xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\" \
         xmlns:table=\"urn:oasis:names:tc:opendocument:xmlns:table:1.0\" \
         xmlns:fo=\"urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0\" \
         xmlns:number=\"urn:oasis:names:tc:opendocument:xmlns:datastyle:1.0\" \
         office:version=\"1.3\">\n\
         <office:automatic-styles>\n\
         <number:percentage-style style:name=\"NPercent\">\
           <number:number number:decimal-places=\"2\" number:min-integer-digits=\"1\"/>\
           <number:text>%</number:text>\
         </number:percentage-style>\n\
         <number:currency-style style:name=\"NCurrency\">\
           <number:number number:decimal-places=\"2\" number:min-integer-digits=\"1\" number:grouping=\"true\"/>\
         </number:currency-style>\n\
         <style:style style:name=\"ceHeader\" style:family=\"table-cell\">\
           <style:text-properties fo:font-weight=\"bold\"/>\
         </style:style>\n\
         <style:style style:name=\"cePercent\" style:family=\"table-cell\" style:data-style-name=\"NPercent\"/>\n\
         <style:style style:name=\"ceCurrency\" style:family=\"table-cell\" style:data-style-name=\"NCurrency\"/>\n",
    );
    for (style, width) in &col_styles {
        let _ = writeln!(
            xml,
            "<style:style style:name=\"{style}\" style:family=\"table-column\">\
             <style:table-column-properties style:column-width=\"{}pt\"/></style:style>",
            num(*width)
        );
    }
    xml.push_str("</office:automatic-styles>\n<office:body><office:spreadsheet>\n");
    xml.push_str(&body);
    xml.push_str("</office:spreadsheet></office:body>\n</office:document-content>\n");
    xml
}

fn write_table_rows(
    out: &mut String,
    table: &SheetTable,
    detect_numbers: bool,
    wrap_headers: bool,
) {
    let rows = table.row_count;
    let cols = table.col_widths_pt.len().max(
        table
            .cells
            .iter()
            .map(|c| c.col + c.col_span)
            .max()
            .unwrap_or(0),
    );
    if rows == 0 || cols == 0 {
        return;
    }

    #[derive(Clone, Copy)]
    enum Slot {
        Origin(usize),
        Covered,
        Empty,
    }
    let mut grid = vec![vec![Slot::Empty; cols]; rows];
    for (idx, cell) in table.cells.iter().enumerate() {
        if cell.row >= rows || cell.col >= cols {
            continue;
        }
        let r_end = (cell.row + cell.row_span.max(1)).min(rows);
        let c_end = (cell.col + cell.col_span.max(1)).min(cols);
        for (r, row_slots) in grid.iter_mut().enumerate().take(r_end).skip(cell.row) {
            for (c, slot) in row_slots.iter_mut().enumerate().take(c_end).skip(cell.col) {
                *slot = if r == cell.row && c == cell.col {
                    Slot::Origin(idx)
                } else {
                    Slot::Covered
                };
            }
        }
    }

    let header_rows = if wrap_headers {
        table.header_rows.min(rows)
    } else {
        0
    };
    for (r, row_slots) in grid.iter().enumerate() {
        if r == 0 && header_rows > 0 {
            out.push_str("<table:table-header-rows>\n");
        }
        out.push_str("<table:table-row>");
        let is_header = r < table.header_rows;
        for &slot in row_slots {
            match slot {
                Slot::Covered => out.push_str("<table:covered-table-cell/>"),
                Slot::Empty => out.push_str("<table:table-cell/>"),
                Slot::Origin(idx) => {
                    let cell = &table.cells[idx];
                    let mut span_attrs = String::new();
                    if cell.col_span > 1 {
                        let _ = write!(
                            span_attrs,
                            " table:number-columns-spanned=\"{}\"",
                            cell.col_span
                        );
                    }
                    if cell.row_span > 1 {
                        let _ = write!(
                            span_attrs,
                            " table:number-rows-spanned=\"{}\"",
                            cell.row_span
                        );
                    }
                    match parse_cell_value(&cell.text, detect_numbers && !is_header) {
                        CellValue::Empty => {
                            let _ = write!(out, "<table:table-cell{span_attrs}/>");
                        }
                        CellValue::Number(value, NumberFormat::Plain) => {
                            let val_str = format_real(value);
                            let _ = write!(
                                out,
                                "<table:table-cell{span_attrs} office:value-type=\"float\" \
                                 office:value=\"{val_str}\"><text:p>{}</text:p></table:table-cell>",
                                escape_text(cell.text.trim()),
                            );
                        }
                        CellValue::Number(value, NumberFormat::Percent) => {
                            let val_str = format_real(value);
                            let _ = write!(
                                out,
                                "<table:table-cell{span_attrs} table:style-name=\"cePercent\" \
                                 office:value-type=\"percentage\" office:value=\"{val_str}\">\
                                 <text:p>{}</text:p></table:table-cell>",
                                escape_text(cell.text.trim()),
                            );
                        }
                        CellValue::Number(value, NumberFormat::Currency(code)) => {
                            let val_str = format_real(value);
                            let curr = code
                                .map(|c| format!(" office:currency=\"{c}\""))
                                .unwrap_or_default();
                            let _ = write!(
                                out,
                                "<table:table-cell{span_attrs} table:style-name=\"ceCurrency\" \
                                 office:value-type=\"currency\"{curr} office:value=\"{val_str}\">\
                                 <text:p>{}</text:p></table:table-cell>",
                                escape_text(cell.text.trim()),
                            );
                        }
                        CellValue::Bool(flag) => {
                            let word = if flag { "true" } else { "false" };
                            let display = if flag { "TRUE" } else { "FALSE" };
                            let _ = write!(
                                out,
                                "<table:table-cell{span_attrs} office:value-type=\"boolean\" \
                                 office:boolean-value=\"{word}\"><text:p>{display}</text:p></table:table-cell>"
                            );
                        }
                        CellValue::Text(text) => {
                            let style = if is_header {
                                " table:style-name=\"ceHeader\""
                            } else {
                                ""
                            };
                            let _ = write!(
                                out,
                                "<table:table-cell{span_attrs}{style} office:value-type=\"string\">\
                                 <text:p>{}</text:p></table:table-cell>",
                                escape_text(&text),
                            );
                        }
                    }
                }
            }
        }
        out.push_str("</table:table-row>\n");
        if header_rows > 0 && r + 1 == header_rows {
            out.push_str("</table:table-header-rows>\n");
        }
    }
}

const STYLES_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<office:document-styles \
xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" \
xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" \
office:version=\"1.3\">\n\
<office:styles/>\n\
</office:document-styles>\n";

const MANIFEST_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<manifest:manifest xmlns:manifest=\"urn:oasis:names:tc:opendocument:xmlns:manifest:1.0\" \
manifest:version=\"1.3\">\n\
<manifest:file-entry manifest:full-path=\"/\" manifest:version=\"1.3\" \
manifest:media-type=\"application/vnd.oasis.opendocument.spreadsheet\"/>\n\
<manifest:file-entry manifest:full-path=\"content.xml\" manifest:media-type=\"text/xml\"/>\n\
<manifest:file-entry manifest:full-path=\"styles.xml\" manifest:media-type=\"text/xml\"/>\n\
<manifest:file-entry manifest:full-path=\"meta.xml\" manifest:media-type=\"text/xml\"/>\n\
</manifest:manifest>\n";

fn meta_xml(info: &DocumentInfo) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <office:document-meta \
         xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" \
         xmlns:meta=\"urn:oasis:names:tc:opendocument:xmlns:meta:1.0\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         office:version=\"1.3\">\n\
         <office:meta>\n\
         <meta:generator>RuPDF</meta:generator>\n\
         <dc:title>{}</dc:title>\n\
         <dc:language>{}</dc:language>\n\
         <dc:date>{}</dc:date>\n\
         </office:meta>\n\
         </office:document-meta>\n",
        escape_text(doc_title(info, "")),
        escape_attribute(doc_language(info)),
        escape_text(modified_timestamp(info)),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_core::archive;
    use rupdf_core::xml::Document;
    use rupdf_core::{Matrix, Path, Point, Rect};
    use rupdf_display::{DisplayList, Event, Paint, StrokeStyle, Text, TextFont, TextSpan};
    use rupdf_font::WritingMode;

    use super::*;
    use crate::webfont::tests::proportional;
    use crate::{OutputFormat, WriterOptions, create_writer};

    #[test]
    fn ods_writes_typed_cells_and_uncompressed_mimetype() {
        let font = proportional(
            "CellFont",
            1000.0,
            " ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789.,$%-",
        );
        let mut b = DisplayList::builder(Rect::new(0.0, 0.0, 260.0, 120.0));
        let style = Arc::new(StrokeStyle {
            width: 1.0,
            ..StrokeStyle::default()
        });
        for &y in &[20.0, 50.0, 80.0] {
            let mut p = Path::new();
            p.move_to(Point::new(20.0, y));
            p.line_to(Point::new(220.0, y));
            b.push(Event::StrokePath {
                path: Arc::new(p),
                style: Arc::clone(&style),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }
        for &x in &[20.0, 120.0, 220.0] {
            let mut p = Path::new();
            p.move_to(Point::new(x, 20.0));
            p.line_to(Point::new(x, 80.0));
            b.push(Event::StrokePath {
                path: Arc::new(p),
                style: Arc::clone(&style),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }
        for &(text, x, y) in &[
            ("Name", 28.0, 40.0),
            ("Total", 128.0, 40.0),
            ("Tax", 28.0, 70.0),
            ("$99.50", 128.0, 70.0),
        ] {
            let mut sp = TextSpan::new(
                TextFont::Font(font.clone()),
                Matrix::scale(10.0, -10.0),
                WritingMode::Horizontal,
            );
            let mut cursor = x;
            for ch in text.chars() {
                let mut buf = [0; 4];
                let id = font.glyph_for_char(ch);
                let adv = id.map_or(0.6, |g| font.advance(g, WritingMode::Horizontal));
                sp.push(
                    id,
                    Point::new(cursor, y),
                    adv,
                    u32::from(ch),
                    ch.encode_utf8(&mut buf),
                );
                cursor += adv * 10.0;
            }
            b.push(Event::FillText {
                text: Arc::new(Text { spans: vec![sp] }),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }

        let (sink, buffer) = Sink::memory();
        let mut writer =
            create_writer(OutputFormat::Ods, WriterOptions::default(), sink).expect("writer");
        writer.add_page(&b.finish()).expect("page");
        writer.finish().expect("finish");
        let bytes = buffer.take();
        assert_eq!(&bytes[30..38], b"mimetype");
        let zip = archive::open(bytes.into()).expect("ZIP");
        assert_eq!(zip.read("mimetype", 128).expect("mime"), ODS_MIME);
        for name in zip.names() {
            if name.ends_with(".xml") {
                let xml = zip.read(&name, 4 << 20).expect("xml");
                assert!(Document::parse(&xml).is_ok(), "invalid XML {name}");
            }
        }
        let content =
            String::from_utf8(zip.read("content.xml", 4 << 20).expect("content")).expect("UTF-8");
        assert!(
            content.contains("office:value-type=\"currency\""),
            "{content}"
        );
        assert!(content.contains("office:value=\"99.5\""), "{content}");
    }
}
