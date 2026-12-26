//! Microsoft Excel (`.xlsx`, ECMA-376 `SpreadsheetML`) writer from extracted tables.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write;

use rupdf_core::number::{format_real, format_real_f32};
use rupdf_core::options::Options;
use rupdf_core::xml::{escape_attribute, escape_text};
use rupdf_display::DisplayList;
use rupdf_stext::StextOptions;

use super::common::{
    CellValue, NumberFormat, SheetTable, TableCollector, col_letters, doc_title, extract_page,
    modified_timestamp, parse_cell_value, take_semantic_stext,
};
use crate::pages::{Context, DocumentInfo, PageExtras, PageWriter};
use crate::{OutputError, Sink, ZipMethod, ZipWriter};

const SS_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const R_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

/// Style indices matching `STYLES_XML`.
const STYLE_GENERAL: u32 = 0;
const STYLE_HEADER: u32 = 1;
const STYLE_PERCENT: u32 = 2;
const STYLE_CURRENCY_USD: u32 = 3;
const STYLE_CURRENCY_EUR: u32 = 4;
const STYLE_CURRENCY_GBP: u32 = 5;
const STYLE_CURRENCY_JPY: u32 = 6;
const STYLE_CURRENCY_GENERIC: u32 = 7;

/// Deduplicated shared strings table in deterministic insertion order.
#[derive(Default)]
struct SharedStrings {
    map: HashMap<String, usize>,
    strings: Vec<String>,
    total_refs: usize,
}

impl SharedStrings {
    fn intern(&mut self, text: &str) -> usize {
        self.total_refs += 1;
        if let Some(&idx) = self.map.get(text) {
            return idx;
        }
        let idx = self.strings.len();
        self.strings.push(text.to_owned());
        self.map.insert(text.to_owned(), idx);
        idx
    }

    fn to_xml(&self) -> String {
        let mut xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
             <sst xmlns=\"{SS_NS}\" count=\"{}\" uniqueCount=\"{}\">\n",
            self.total_refs,
            self.strings.len()
        );
        for s in &self.strings {
            let _ = writeln!(
                xml,
                "<si><t xml:space=\"preserve\">{}</t></si>",
                escape_text(s)
            );
        }
        xml.push_str("</sst>\n");
        xml
    }
}

struct XlsxWriter {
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
    Ok(Box::new(XlsxWriter {
        stext,
        context,
        info: DocumentInfo::default(),
        detect_numbers,
        one_sheet,
        tables: TableCollector::new(join_tables, tolerance),
        zip: ZipWriter::new(sink.into_single()?),
    }))
}

impl PageWriter for XlsxWriter {
    fn set_info(&mut self, info: &DocumentInfo) {
        self.info = info.clone();
    }

    fn page(&mut self, page: &DisplayList, _extras: &PageExtras) -> Result<(), OutputError> {
        let extracted = extract_page(page, &self.stext, &self.context)?;
        self.tables.push_page(&extracted);
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), OutputError> {
        let extracted = self.tables.into_tables();
        let mut sst = SharedStrings::default();
        let mut sheets: Vec<(String, String)> = Vec::new();

        if extracted.is_empty() {
            sheets.push(("Sheet1".to_owned(), empty_sheet_xml()));
        } else if self.one_sheet {
            let xml = write_combined_sheet(&extracted, self.detect_numbers, &mut sst);
            sheets.push(("Tables".to_owned(), xml));
        } else {
            for (index, table) in extracted.iter().enumerate() {
                let name = format!("Table {}", index + 1);
                let xml = write_sheet(table, self.detect_numbers, &mut sst);
                sheets.push((name, xml));
            }
        }

        self.zip.add(
            "[Content_Types].xml",
            content_types_xml(sheets.len()).as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip
            .add("_rels/.rels", ROOT_RELS.as_bytes(), ZipMethod::Deflate)?;
        self.zip.add(
            "docProps/core.xml",
            core_xml(&self.info).as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip
            .add("docProps/app.xml", app_xml().as_bytes(), ZipMethod::Deflate)?;
        self.zip.add(
            "xl/workbook.xml",
            workbook_xml(&sheets).as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip.add(
            "xl/_rels/workbook.xml.rels",
            workbook_rels_xml(sheets.len()).as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip
            .add("xl/styles.xml", STYLES_XML.as_bytes(), ZipMethod::Deflate)?;
        self.zip.add(
            "xl/sharedStrings.xml",
            sst.to_xml().as_bytes(),
            ZipMethod::Deflate,
        )?;
        for (index, (_, xml)) in sheets.iter().enumerate() {
            let path = format!("xl/worksheets/sheet{}.xml", index + 1);
            self.zip.add(&path, xml.as_bytes(), ZipMethod::Deflate)?;
        }
        self.zip.finish()?;
        Ok(())
    }
}

fn empty_sheet_xml() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <worksheet xmlns=\"{SS_NS}\"><sheetData/></worksheet>\n"
    )
}

fn write_sheet(table: &SheetTable, detect_numbers: bool, sst: &mut SharedStrings) -> String {
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <worksheet xmlns=\"{SS_NS}\">\n"
    );
    if !table.col_widths_pt.is_empty() {
        xml.push_str("<cols>\n");
        for (index, &width_pt) in table.col_widths_pt.iter().enumerate() {
            // Roughly 6 pt per Excel character unit.
            let chars = (width_pt / 6.0).clamp(8.0, 120.0);
            let col = index + 1;
            let _ = writeln!(
                xml,
                "<col min=\"{col}\" max=\"{col}\" width=\"{}\" customWidth=\"1\"/>",
                format_real_f32(chars)
            );
        }
        xml.push_str("</cols>\n");
    }
    xml.push_str("<sheetData>\n");
    let mut merges = Vec::new();
    append_sheet_rows(&mut xml, table, 0, detect_numbers, sst, &mut merges);
    xml.push_str("</sheetData>\n");
    write_merges(&mut xml, &merges);
    xml.push_str("</worksheet>\n");
    xml
}

fn write_combined_sheet(
    tables: &[SheetTable],
    detect_numbers: bool,
    sst: &mut SharedStrings,
) -> String {
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <worksheet xmlns=\"{SS_NS}\">\n<sheetData>\n"
    );
    let mut merges = Vec::new();
    let mut row_offset = 0;
    for (idx, table) in tables.iter().enumerate() {
        if idx > 0 {
            row_offset += 1;
        }
        append_sheet_rows(
            &mut xml,
            table,
            row_offset,
            detect_numbers,
            sst,
            &mut merges,
        );
        row_offset += table.row_count;
    }
    xml.push_str("</sheetData>\n");
    write_merges(&mut xml, &merges);
    xml.push_str("</worksheet>\n");
    xml
}

fn append_sheet_rows(
    xml: &mut String,
    table: &SheetTable,
    row_offset: usize,
    detect_numbers: bool,
    sst: &mut SharedStrings,
    merges: &mut Vec<String>,
) {
    let mut by_row: Vec<Vec<usize>> = vec![Vec::new(); table.row_count];
    for (idx, cell) in table.cells.iter().enumerate() {
        if let Some(bucket) = by_row.get_mut(cell.row) {
            bucket.push(idx);
        }
    }
    for (r, indices) in by_row.iter_mut().enumerate() {
        indices.sort_by_key(|&idx| table.cells[idx].col);
        let excel_row = row_offset + r + 1;
        let _ = write!(xml, "<row r=\"{excel_row}\">");
        let is_header = r < table.header_rows;
        for &idx in indices.iter() {
            let cell = &table.cells[idx];
            let col_ref = format!("{}{excel_row}", col_letters(cell.col));
            if cell.row_span > 1 || cell.col_span > 1 {
                let end_col = col_letters(cell.col + cell.col_span - 1);
                let end_row = excel_row + cell.row_span - 1;
                merges.push(format!("{col_ref}:{end_col}{end_row}"));
            }
            match parse_cell_value(&cell.text, detect_numbers && !is_header) {
                CellValue::Empty => {
                    if is_header {
                        let _ = write!(xml, "<c r=\"{col_ref}\" s=\"{STYLE_HEADER}\"/>");
                    }
                }
                CellValue::Number(value, format) => {
                    let style = match format {
                        NumberFormat::Plain => STYLE_GENERAL,
                        NumberFormat::Percent => STYLE_PERCENT,
                        NumberFormat::Currency(Some("USD")) => STYLE_CURRENCY_USD,
                        NumberFormat::Currency(Some("EUR")) => STYLE_CURRENCY_EUR,
                        NumberFormat::Currency(Some("GBP")) => STYLE_CURRENCY_GBP,
                        NumberFormat::Currency(Some("JPY")) => STYLE_CURRENCY_JPY,
                        NumberFormat::Currency(_) => STYLE_CURRENCY_GENERIC,
                    };
                    let s_attr = if style == STYLE_GENERAL {
                        String::new()
                    } else {
                        format!(" s=\"{style}\"")
                    };
                    let _ = write!(
                        xml,
                        "<c r=\"{col_ref}\"{s_attr}><v>{}</v></c>",
                        format_real(value)
                    );
                }
                CellValue::Bool(flag) => {
                    let _ = write!(
                        xml,
                        "<c r=\"{col_ref}\" t=\"b\"><v>{}</v></c>",
                        u8::from(flag)
                    );
                }
                CellValue::Text(text) => {
                    let sst_idx = sst.intern(&text);
                    let s_attr = if is_header {
                        format!(" s=\"{STYLE_HEADER}\"")
                    } else {
                        String::new()
                    };
                    let _ = write!(
                        xml,
                        "<c r=\"{col_ref}\"{s_attr} t=\"s\"><v>{sst_idx}</v></c>"
                    );
                }
            }
        }
        xml.push_str("</row>\n");
    }
}

fn write_merges(xml: &mut String, merges: &[String]) {
    if merges.is_empty() {
        return;
    }
    let _ = writeln!(xml, "<mergeCells count=\"{}\">", merges.len());
    for range in merges {
        let _ = writeln!(xml, "<mergeCell ref=\"{range}\"/>");
    }
    xml.push_str("</mergeCells>\n");
}

const ROOT_RELS: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/>\n\
<Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties\" Target=\"docProps/core.xml\"/>\n\
<Relationship Id=\"rId3\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties\" Target=\"docProps/app.xml\"/>\n\
</Relationships>\n";

const STYLES_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<styleSheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\n\
<numFmts count=\"4\">\n\
  <numFmt numFmtId=\"164\" formatCode=\"&quot;$&quot;#,##0.00\"/>\n\
  <numFmt numFmtId=\"165\" formatCode=\"&quot;\u{20AC}&quot;#,##0.00\"/>\n\
  <numFmt numFmtId=\"166\" formatCode=\"&quot;\u{00A3}&quot;#,##0.00\"/>\n\
  <numFmt numFmtId=\"167\" formatCode=\"&quot;\u{00A5}&quot;#,##0.00\"/>\n\
</numFmts>\n\
<fonts count=\"2\">\n\
  <font><sz val=\"11\"/><name val=\"Calibri\"/></font>\n\
  <font><b/><sz val=\"11\"/><name val=\"Calibri\"/></font>\n\
</fonts>\n\
<fills count=\"2\">\n\
  <fill><patternFill patternType=\"none\"/></fill>\n\
  <fill><patternFill patternType=\"gray125\"/></fill>\n\
</fills>\n\
<borders count=\"1\">\n\
  <border><left/><right/><top/><bottom/><diagonal/></border>\n\
</borders>\n\
<cellStyleXfs count=\"1\">\n\
  <xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/>\n\
</cellStyleXfs>\n\
<cellXfs count=\"8\">\n\
  <xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/>\n\
  <xf numFmtId=\"0\" fontId=\"1\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyFont=\"1\"/>\n\
  <xf numFmtId=\"10\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyNumberFormat=\"1\"/>\n\
  <xf numFmtId=\"164\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyNumberFormat=\"1\"/>\n\
  <xf numFmtId=\"165\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyNumberFormat=\"1\"/>\n\
  <xf numFmtId=\"166\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyNumberFormat=\"1\"/>\n\
  <xf numFmtId=\"167\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyNumberFormat=\"1\"/>\n\
  <xf numFmtId=\"4\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyNumberFormat=\"1\"/>\n\
</cellXfs>\n\
</styleSheet>\n";

fn content_types_xml(sheet_count: usize) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\n\
         <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\n\
         <Default Extension=\"xml\" ContentType=\"application/xml\"/>\n\
         <Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/>\n\
         <Override PartName=\"/xl/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml\"/>\n\
         <Override PartName=\"/xl/sharedStrings.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml\"/>\n\
         <Override PartName=\"/docProps/core.xml\" ContentType=\"application/vnd.openxmlformats-package.core-properties+xml\"/>\n\
         <Override PartName=\"/docProps/app.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.extended-properties+xml\"/>\n",
    );
    for idx in 1..=sheet_count {
        let _ = writeln!(
            xml,
            "<Override PartName=\"/xl/worksheets/sheet{idx}.xml\" \
             ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>"
        );
    }
    xml.push_str("</Types>\n");
    xml
}

fn workbook_xml(sheets: &[(String, String)]) -> String {
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <workbook xmlns=\"{SS_NS}\" xmlns:r=\"{R_NS}\">\n<sheets>\n"
    );
    for (idx, (name, _)) in sheets.iter().enumerate() {
        let id = idx + 1;
        let _ = writeln!(
            xml,
            "<sheet name=\"{}\" sheetId=\"{id}\" r:id=\"rId{id}\"/>",
            escape_attribute(name)
        );
    }
    xml.push_str("</sheets>\n</workbook>\n");
    xml
}

fn workbook_rels_xml(sheet_count: usize) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n",
    );
    for idx in 1..=sheet_count {
        let _ = writeln!(
            xml,
            "<Relationship Id=\"rId{idx}\" \
             Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" \
             Target=\"worksheets/sheet{idx}.xml\"/>"
        );
    }
    let styles_id = sheet_count + 1;
    let sst_id = sheet_count + 2;
    let _ = writeln!(
        xml,
        "<Relationship Id=\"rId{styles_id}\" \
         Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" \
         Target=\"styles.xml\"/>\n\
         <Relationship Id=\"rId{sst_id}\" \
         Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings\" \
         Target=\"sharedStrings.xml\"/>\n\
         </Relationships>"
    );
    xml
}

fn core_xml(info: &DocumentInfo) -> String {
    let modified = escape_text(modified_timestamp(info));
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <cp:coreProperties \
         xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:dcterms=\"http://purl.org/dc/terms/\" \
         xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\n\
         <dc:title>{}</dc:title>\n\
         <dcterms:created xsi:type=\"dcterms:W3CDTF\">{modified}</dcterms:created>\n\
         <dcterms:modified xsi:type=\"dcterms:W3CDTF\">{modified}</dcterms:modified>\n\
         </cp:coreProperties>\n",
        escape_text(doc_title(info, ""))
    )
}

fn app_xml() -> &'static str {
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
     <Properties xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/extended-properties\">\n\
     <Application>RuPDF</Application>\n\
     </Properties>\n"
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

    fn table_page(rows: &[(&str, &str, &str)]) -> DisplayList {
        let font = proportional(
            "CellFont",
            1000.0,
            " ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789.,$%-()\u{20AC}\u{00A3}\u{00A5}",
        );
        let mut b = DisplayList::builder(Rect::new(0.0, 0.0, 360.0, 200.0));
        let style = Arc::new(StrokeStyle {
            width: 1.0,
            ..StrokeStyle::default()
        });
        let row_h = 30.0;
        let top = 20.0;
        let bottom = top + rows.len() as f32 * row_h;
        for r in 0..=rows.len() {
            let y = top + r as f32 * row_h;
            let mut p = Path::new();
            p.move_to(Point::new(20.0, y));
            p.line_to(Point::new(320.0, y));
            b.push(Event::StrokePath {
                path: Arc::new(p),
                style: Arc::clone(&style),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }
        for &x in &[20.0, 120.0, 220.0, 320.0] {
            let mut p = Path::new();
            p.move_to(Point::new(x, top));
            p.line_to(Point::new(x, bottom));
            b.push(Event::StrokePath {
                path: Arc::new(p),
                style: Arc::clone(&style),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }
        for (r, &(c0, c1, c2)) in rows.iter().enumerate() {
            let y = top + r as f32 * row_h + 20.0;
            for (c, content) in [c0, c1, c2].into_iter().enumerate() {
                let mut cursor = 28.0 + c as f32 * 100.0;
                let mut sp = TextSpan::new(
                    TextFont::Font(font.clone()),
                    Matrix::scale(10.0, -10.0),
                    WritingMode::Horizontal,
                );
                for ch in content.chars() {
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
        }
        b.finish()
    }

    #[test]
    fn xlsx_detects_numbers_and_joins_continued_tables() {
        let p1 = table_page(&[("Item", "Price", "Rate"), ("Pen", "$1,250.50", "12.5%")]);
        let p2 = table_page(&[("Item", "Price", "Rate"), ("Pad", "42", "50%")]);
        let (sink, buffer) = Sink::memory();
        let mut writer =
            create_writer(OutputFormat::Xlsx, WriterOptions::default(), sink).expect("writer");
        writer.add_page(&p1).expect("p1");
        writer.add_page(&p2).expect("p2");
        writer.finish().expect("finish");

        let zip = archive::open(buffer.take().into()).expect("ZIP");
        for name in zip.names() {
            if name.ends_with(".xml") || name.ends_with(".rels") {
                let xml = zip.read(&name, 4 << 20).expect("entry");
                assert!(Document::parse(&xml).is_ok(), "invalid XML {name}");
            }
        }
        let sheet = String::from_utf8(
            zip.read("xl/worksheets/sheet1.xml", 4 << 20)
                .expect("sheet"),
        )
        .expect("UTF-8");
        // Joined into one table of 3 rows (header + Pen + Pad), with typed numeric values.
        assert!(sheet.contains("<v>1250.5</v>"), "{sheet}");
        assert!(sheet.contains("s=\"3\"><v>1250.5</v>"), "{sheet}");
        assert!(sheet.contains("<v>0.125</v>"), "{sheet}");
        assert!(sheet.contains("<v>42</v>"), "{sheet}");
        assert!(sheet.contains("<v>0.5</v>"), "{sheet}");
        assert!(!zip.contains("xl/worksheets/sheet2.xml"));

        let app_props = String::from_utf8(zip.read("docProps/app.xml", 4 << 20).expect("app.xml"))
            .expect("UTF-8");
        assert!(!app_props.contains("<Sheets>"), "{app_props}");

        let styles =
            String::from_utf8(zip.read("xl/styles.xml", 4 << 20).expect("styles")).expect("UTF-8");
        for symbol in ["$", "\u{20AC}", "\u{00A3}", "\u{00A5}"] {
            assert!(styles.contains(symbol), "missing {symbol} in {styles}");
        }
    }

    #[test]
    fn xlsx_preserves_distinct_currency_styles_and_keeps_parenthesized_integers_as_text() {
        let p = table_page(&[
            ("Currency", "Amount", "Ref"),
            ("Euro", "\u{20AC}45.00", "(1)"),
            ("Pound", "\u{00A3}80.25", "(2)"),
            ("Yen", "\u{00A5}900", "($15)"),
        ]);
        let (sink, buffer) = Sink::memory();
        let mut writer =
            create_writer(OutputFormat::Xlsx, WriterOptions::default(), sink).expect("writer");
        writer.add_page(&p).expect("page");
        writer.finish().expect("finish");

        let zip = archive::open(buffer.take().into()).expect("ZIP");
        let sheet = String::from_utf8(
            zip.read("xl/worksheets/sheet1.xml", 4 << 20)
                .expect("sheet"),
        )
        .expect("UTF-8");
        assert!(sheet.contains("r=\"B2\" s=\"4\"><v>45</v>"), "{sheet}");
        assert!(sheet.contains("r=\"B3\" s=\"5\"><v>80.25</v>"), "{sheet}");
        assert!(sheet.contains("r=\"B4\" s=\"6\"><v>900</v>"), "{sheet}");
        assert!(sheet.contains("r=\"C4\" s=\"3\"><v>-15</v>"), "{sheet}");
        // `(1)` and `(2)` remain shared strings (`t="s"`), not `-1` / `-2`.
        assert!(!sheet.contains("<v>-1</v>"), "{sheet}");
        assert!(!sheet.contains("<v>-2</v>"), "{sheet}");
        let sst = String::from_utf8(
            zip.read("xl/sharedStrings.xml", 4 << 20)
                .expect("sharedStrings"),
        )
        .expect("UTF-8");
        assert!(
            sst.contains(">(1)</t>") && sst.contains(">(2)</t>"),
            "{sst}"
        );
    }
}
