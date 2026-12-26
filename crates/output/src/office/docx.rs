//! Microsoft Word (`.docx`, ECMA-376 `WordprocessingML`) writer.
//!
//! Supports both flowing layout (`mode=flow`, default) and exact-position frames (`mode=frames`),
//! with headings, lists, merged-cell tables, embedded images, hyperlinks, page sizes/breaks, and
//! right-to-left text.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write;

use rupdf_core::options::Options;
use rupdf_core::xml::{escape_attribute, escape_text};
use rupdf_core::{ColorRgba8, Rect};
use rupdf_display::{DisplayList, Link};
use rupdf_stext::{
    Block, BlockContent, ImageBlock, StextOptions, Style, Table, TextBlock, TextChar, TextPage,
    TextRole,
};

use super::common::{
    ImageStore, LayoutMode, ListMarker, ResolvedLink, Run, StoredImage, build_runs,
    detect_list_marker, doc_language, doc_title, extract_page, hex_6, image_bounds, is_rtl_chars,
    modified_timestamp, pt_to_emu, pt_to_half_pt, pt_to_twips, pt_to_twips_i32, running_chars,
    take_layout_mode, take_semantic_stext,
};
use crate::pages::{Context, DocumentInfo, PageExtras, PageWriter};
use crate::{OutputError, Sink, ZipEntry, ZipMethod, ZipWriter};

const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const R_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const WP_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing";
const A_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const PIC_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/picture";

/// Relationship target recorded for `word/_rels/document.xml.rels`.
struct Rel {
    id: String,
    rel_type: &'static str,
    target: String,
    external: bool,
}

struct DocxWriter {
    mode: LayoutMode,
    stext: StextOptions,
    context: Context,
    info: DocumentInfo,
    zip: ZipWriter<Box<dyn Write + Send>>,
    /// Compressed `word/document.xml` streamed page by page.
    document: ZipEntry,
    images: ImageStore,
    /// `word/media/imageN.ext` -> `rId...`
    image_rels: HashMap<usize, String>,
    /// External URI -> `rId...`
    link_rels: HashMap<String, String>,
    rels: Vec<Rel>,
    next_rel: usize,
    next_drawing_id: usize,
    /// Ordered list overrides (`numId`, `start_value`). `numId=1` is bullet list.
    ordered_lists: Vec<(usize, u32)>,
    active_ordered_num: Option<usize>,
    last_page_size: Option<(u32, u32)>,
    page_count: usize,
}

pub(super) fn writer(
    options: &mut Options,
    context: Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    let mode = take_layout_mode(options)?;
    let stext = take_semantic_stext(options, false)?;
    let zip = ZipWriter::new(sink.into_single()?);
    let mut document = ZipEntry::new("word/document.xml");
    write!(
        document,
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <w:document xmlns:w=\"{W_NS}\" xmlns:r=\"{R_NS}\" \
         xmlns:wp=\"{WP_NS}\" xmlns:a=\"{A_NS}\" xmlns:pic=\"{PIC_NS}\">\n\
         <w:body>\n"
    )?;
    let rels = vec![
        Rel {
            id: "rId1".to_owned(),
            rel_type: "http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles",
            target: "styles.xml".to_owned(),
            external: false,
        },
        Rel {
            id: "rId2".to_owned(),
            rel_type: "http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering",
            target: "numbering.xml".to_owned(),
            external: false,
        },
    ];
    Ok(Box::new(DocxWriter {
        mode,
        stext,
        context,
        info: DocumentInfo::default(),
        zip,
        document,
        images: ImageStore::new("word/media"),
        image_rels: HashMap::new(),
        link_rels: HashMap::new(),
        rels,
        next_rel: 3,
        next_drawing_id: 1,
        ordered_lists: Vec::new(),
        active_ordered_num: None,
        last_page_size: None,
        page_count: 0,
    }))
}

impl DocxWriter {
    fn rel_for_image(&mut self, stored: &StoredImage) -> String {
        if let Some(id) = self.image_rels.get(&stored.index) {
            return id.clone();
        }
        let id = format!("rId{}", self.next_rel);
        self.next_rel += 1;
        self.rels.push(Rel {
            id: id.clone(),
            rel_type: "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image",
            target: format!("media/{}", stored.filename),
            external: false,
        });
        self.image_rels.insert(stored.index, id.clone());
        id
    }

    fn rel_for_uri(&mut self, uri: &str) -> String {
        if let Some(id) = self.link_rels.get(uri) {
            return id.clone();
        }
        let id = format!("rId{}", self.next_rel);
        self.next_rel += 1;
        self.rels.push(Rel {
            id: id.clone(),
            rel_type:
                "http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink",
            target: uri.to_owned(),
            external: true,
        });
        self.link_rels.insert(uri.to_owned(), id.clone());
        id
    }

    fn next_ordered_num(&mut self, start: u32) -> usize {
        let num_id = 2 + self.ordered_lists.len();
        self.ordered_lists.push((num_id, start.max(1)));
        num_id
    }

    fn sect_pr_xml(&self, (width, height): (u32, u32)) -> String {
        let orient = if width > height {
            " w:orient=\"landscape\""
        } else {
            ""
        };
        let margin = if self.mode == LayoutMode::Frames {
            0
        } else {
            720
        };
        format!(
            "<w:sectPr>\
             <w:pgSz w:w=\"{width}\" w:h=\"{height}\"{orient}/>\
             <w:pgMar w:top=\"{margin}\" w:right=\"{margin}\" w:bottom=\"{margin}\" \
             w:left=\"{margin}\" w:header=\"360\" w:footer=\"360\" w:gutter=\"0\"/>\
             </w:sectPr>"
        )
    }

    fn write_blocks(
        &mut self,
        page: &TextPage,
        blocks: &[Block],
        links: &[Link],
        in_table: bool,
    ) -> Result<bool, OutputError> {
        let mut wrote_any = false;
        let bounds = page.bounds();
        for block in blocks {
            match &block.content {
                BlockContent::Text(text) => {
                    if text.role != TextRole::ListItem {
                        self.active_ordered_num = None;
                    }
                    if self.mode == LayoutMode::Frames && !in_table {
                        self.write_framed_text(page, text, block.bbox, bounds, links)?;
                    } else {
                        self.write_flow_text(page, text, links)?;
                    }
                    wrote_any = true;
                }
                BlockContent::Image(image) => {
                    self.active_ordered_num = None;
                    self.write_image(image, bounds, in_table)?;
                    wrote_any = true;
                }
                BlockContent::Grid(table) => {
                    self.active_ordered_num = None;
                    self.write_table(page, table, links)?;
                    wrote_any = true;
                }
                BlockContent::Structure(structure) => {
                    if self.write_blocks(page, &structure.children, links, in_table)? {
                        wrote_any = true;
                    }
                }
                _ => {}
            }
        }
        Ok(wrote_any)
    }

    fn write_flow_text(
        &mut self,
        page: &TextPage,
        block: &TextBlock,
        links: &[Link],
    ) -> Result<(), OutputError> {
        let lines = page.block_lines(block);
        if lines.is_empty() {
            return Ok(());
        }
        if block.role == TextRole::Code {
            let mut ppr = String::from("<w:pPr><w:pStyle w:val=\"Code\"/>");
            let first_chars = page.line_chars(&lines[0]);
            if is_rtl_chars(first_chars) {
                ppr.push_str("<w:bidi/>");
            }
            ppr.push_str("</w:pPr>");
            write!(self.document, "<w:p>{ppr}")?;
            for (idx, line) in lines.iter().enumerate() {
                if idx > 0 {
                    self.document.write_all(b"<w:r><w:br/></w:r>")?;
                }
                let runs = build_runs(page, page.line_chars(line), links, self.context.page_map());
                self.write_runs(&runs)?;
            }
            self.document.write_all(b"</w:p>\n")?;
            return Ok(());
        }

        let chars = running_chars(page, lines);
        let rtl = is_rtl_chars(&chars);
        let mut ppr = String::from("<w:pPr>");
        let mut slice: &[TextChar] = &chars;

        match block.role {
            TextRole::Heading(level) => {
                let level = level.clamp(1, 6);
                let _ = write!(ppr, "<w:pStyle w:val=\"Heading{level}\"/>");
            }
            TextRole::ListItem => {
                ppr.push_str("<w:pStyle w:val=\"ListParagraph\"/>");
                match detect_list_marker(&chars) {
                    Some((ListMarker::Number(start), skip)) => {
                        let num_id = match self.active_ordered_num {
                            Some(id) => id,
                            None => {
                                let id = self.next_ordered_num(start);
                                self.active_ordered_num = Some(id);
                                id
                            }
                        };
                        let _ = write!(
                            ppr,
                            "<w:numPr><w:ilvl w:val=\"0\"/><w:numId w:val=\"{num_id}\"/></w:numPr>"
                        );
                        slice = chars.get(skip..).unwrap_or_default();
                    }
                    Some((ListMarker::Bullet, skip)) => {
                        self.active_ordered_num = None;
                        ppr.push_str(
                            "<w:numPr><w:ilvl w:val=\"0\"/><w:numId w:val=\"1\"/></w:numPr>",
                        );
                        slice = chars.get(skip..).unwrap_or_default();
                    }
                    Some((ListMarker::Letter, _)) | None => {
                        self.active_ordered_num = None;
                    }
                }
            }
            TextRole::Caption => ppr.push_str("<w:pStyle w:val=\"Caption\"/>"),
            _ => {}
        }
        if rtl {
            ppr.push_str("<w:bidi/>");
        }
        ppr.push_str("</w:pPr>");

        let runs = build_runs(page, slice, links, self.context.page_map());
        write!(self.document, "<w:p>{ppr}")?;
        self.write_runs(&runs)?;
        self.document.write_all(b"</w:p>\n")?;
        Ok(())
    }

    fn write_framed_text(
        &mut self,
        page: &TextPage,
        block: &TextBlock,
        _block_bbox: Rect,
        page_bounds: Rect,
        links: &[Link],
    ) -> Result<(), OutputError> {
        for line in page.block_lines(block) {
            let chars = page.line_chars(line);
            if chars.is_empty() {
                continue;
            }
            let rtl = is_rtl_chars(chars);
            let x = pt_to_twips_i32(line.bbox.x0 - page_bounds.x0);
            let y = pt_to_twips_i32(line.bbox.y0 - page_bounds.y0);
            let w = pt_to_twips(line.bbox.width().max(12.0) + 4.0);
            let h = pt_to_twips(line.bbox.height().max(line.size));
            let bidi = if rtl { "<w:bidi/>" } else { "" };
            write!(
                self.document,
                "<w:p><w:pPr>\
                 <w:framePr w:w=\"{w}\" w:h=\"{h}\" w:hRule=\"atLeast\" \
                 w:hAnchor=\"page\" w:vAnchor=\"page\" w:x=\"{x}\" w:y=\"{y}\" w:wrap=\"none\"/>\
                 <w:spacing w:before=\"0\" w:after=\"0\"/>\
                 {bidi}</w:pPr>"
            )?;
            let runs = build_runs(page, chars, links, self.context.page_map());
            self.write_runs(&runs)?;
            self.document.write_all(b"</w:p>\n")?;
        }
        Ok(())
    }

    fn write_runs(&mut self, runs: &[Run]) -> Result<(), OutputError> {
        let mut index = 0;
        while let Some(first) = runs.get(index) {
            let link = first.link.clone();
            let mut end = index + 1;
            while runs.get(end).is_some_and(|r| r.link == link) {
                end += 1;
            }
            let group = &runs[index..end];
            match &link {
                Some(ResolvedLink::External(uri)) => {
                    let rel_id = self.rel_for_uri(uri);
                    write!(self.document, "<w:hyperlink r:id=\"{rel_id}\">")?;
                    for run in group {
                        self.write_single_run(run, true)?;
                    }
                    self.document.write_all(b"</w:hyperlink>")?;
                }
                Some(ResolvedLink::InternalPage(page_num)) => {
                    write!(self.document, "<w:hyperlink w:anchor=\"page_{page_num}\">")?;
                    for run in group {
                        self.write_single_run(run, true)?;
                    }
                    self.document.write_all(b"</w:hyperlink>")?;
                }
                None => {
                    for run in group {
                        self.write_single_run(run, false)?;
                    }
                }
            }
            index = end;
        }
        Ok(())
    }

    fn write_single_run(&mut self, run: &Run, is_link: bool) -> Result<(), OutputError> {
        let font = escape_attribute(&run.font);
        let sz = pt_to_half_pt(run.size_pt);
        let mut rpr = format!(
            "<w:rPr><w:rFonts w:ascii=\"{font}\" w:hAnsi=\"{font}\" w:eastAsia=\"{font}\" \
             w:cs=\"{font}\"/><w:sz w:val=\"{sz}\"/><w:szCs w:val=\"{sz}\"/>"
        );
        if run.style.contains(Style::BOLD) {
            rpr.push_str("<w:b/><w:bCs/>");
        }
        if run.style.contains(Style::ITALIC) {
            rpr.push_str("<w:i/><w:iCs/>");
        }
        if run.style.contains(Style::UNDERLINE) || is_link {
            rpr.push_str("<w:u w:val=\"single\"/>");
        }
        if run.style.contains(Style::STRIKEOUT) {
            rpr.push_str("<w:strike/>");
        }
        if run.style.contains(Style::HIGHLIGHT) {
            rpr.push_str("<w:highlight w:val=\"yellow\"/>");
        }
        if run.style.contains(Style::SUPERSCRIPT) {
            rpr.push_str("<w:vertAlign w:val=\"superscript\"/>");
        } else if run.style.contains(Style::SUBSCRIPT) {
            rpr.push_str("<w:vertAlign w:val=\"subscript\"/>");
        }
        if run.color != ColorRgba8::BLACK {
            let _ = write!(rpr, "<w:color w:val=\"{}\"/>", hex_6(run.color));
        } else if is_link {
            rpr.push_str("<w:color w:val=\"0563C1\"/>");
        }
        if run.rtl {
            rpr.push_str("<w:rtl/>");
        }
        rpr.push_str("</w:rPr>");
        write!(
            self.document,
            "<w:r>{rpr}<w:t xml:space=\"preserve\">{}</w:t></w:r>",
            escape_text(&run.text),
        )?;
        Ok(())
    }

    fn write_image(
        &mut self,
        block: &ImageBlock,
        page_bounds: Rect,
        in_table: bool,
    ) -> Result<(), OutputError> {
        let stored = self.images.add_block(block, &self.context, &mut self.zip)?;
        let rel_id = self.rel_for_image(&stored);
        let draw_id = self.next_drawing_id;
        self.next_drawing_id += 1;
        let cx = pt_to_emu(stored.width_pt).max(1);
        let cy = pt_to_emu(stored.height_pt).max(1);
        let descr = escape_attribute(block.alternate.as_deref().unwrap_or(""));
        let graphic = format!(
            "<a:graphic><a:graphicData uri=\"{PIC_NS}\">\
             <pic:pic>\
             <pic:nvPicPr>\
               <pic:cNvPr id=\"{draw_id}\" name=\"{}\" descr=\"{descr}\"/>\
               <pic:cNvPicPr/>\
             </pic:nvPicPr>\
             <pic:blipFill>\
               <a:blip r:embed=\"{rel_id}\"/>\
               <a:stretch><a:fillRect/></a:stretch>\
             </pic:blipFill>\
             <pic:spPr>\
               <a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm>\
               <a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom>\
             </pic:spPr>\
             </pic:pic>\
             </a:graphicData></a:graphic>",
            escape_attribute(&stored.filename),
        );

        let drawing = if self.mode == LayoutMode::Frames && !in_table {
            let rect = image_bounds(block);
            let x = pt_to_emu(rect.x0 - page_bounds.x0);
            let y = pt_to_emu(rect.y0 - page_bounds.y0);
            format!(
                "<w:drawing><wp:anchor distT=\"0\" distB=\"0\" distL=\"0\" distR=\"0\" \
                 simplePos=\"0\" relativeHeight=\"{}\" behindDoc=\"1\" locked=\"0\" \
                 layoutInCell=\"1\" allowOverlap=\"1\">\
                 <wp:simplePos x=\"0\" y=\"0\"/>\
                 <wp:positionH relativeFrom=\"page\"><wp:posOffset>{x}</wp:posOffset></wp:positionH>\
                 <wp:positionV relativeFrom=\"page\"><wp:posOffset>{y}</wp:posOffset></wp:positionV>\
                 <wp:extent cx=\"{cx}\" cy=\"{cy}\"/>\
                 <wp:wrapNone/>\
                 <wp:docPr id=\"{draw_id}\" name=\"Picture {draw_id}\" descr=\"{descr}\"/>\
                 {graphic}\
                 </wp:anchor></w:drawing>",
                251_658_240 + draw_id,
            )
        } else {
            format!(
                "<w:drawing><wp:inline distT=\"0\" distB=\"0\" distL=\"0\" distR=\"0\">\
                 <wp:extent cx=\"{cx}\" cy=\"{cy}\"/>\
                 <wp:docPr id=\"{draw_id}\" name=\"Picture {draw_id}\" descr=\"{descr}\"/>\
                 {graphic}\
                 </wp:inline></w:drawing>"
            )
        };
        writeln!(self.document, "<w:p><w:r>{drawing}</w:r></w:p>")?;
        Ok(())
    }

    fn write_table(
        &mut self,
        page: &TextPage,
        table: &Table,
        links: &[Link],
    ) -> Result<(), OutputError> {
        let cols = table.columns();
        let rows = table.rows();
        if cols == 0 || rows == 0 {
            return Ok(());
        }
        let col_widths: Vec<u32> = table
            .column_edges
            .windows(2)
            .map(|w| pt_to_twips((w[1] - w[0]).max(20.0)))
            .collect();
        let total_w: u32 = col_widths.iter().copied().sum();

        write!(
            self.document,
            "<w:tbl><w:tblPr><w:tblStyle w:val=\"TableGrid\"/>\
             <w:tblW w:w=\"{total_w}\" w:type=\"dxa\"/>\
             <w:tblBorders>\
               <w:top w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"BFBFBF\"/>\
               <w:left w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"BFBFBF\"/>\
               <w:bottom w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"BFBFBF\"/>\
               <w:right w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"BFBFBF\"/>\
               <w:insideH w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"BFBFBF\"/>\
               <w:insideV w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"BFBFBF\"/>\
             </w:tblBorders></w:tblPr><w:tblGrid>"
        )?;
        for width in &col_widths {
            write!(self.document, "<w:gridCol w:w=\"{width}\"/>")?;
        }
        self.document.write_all(b"</w:tblGrid>\n")?;

        // Track slot state across rows for horizontal (`gridSpan`) and vertical (`vMerge`) merges.
        #[derive(Clone, Copy)]
        enum Slot {
            Origin(usize),
            VerticalContinue { col_span: usize },
            HorizontalSkip,
            Empty,
        }
        let mut grid = vec![vec![Slot::Empty; cols]; rows];
        for (cell_idx, cell) in table.cells.iter().enumerate() {
            let r0 = cell.row as usize;
            let c0 = cell.column as usize;
            let rs = (cell.row_span as usize).max(1);
            let cs = (cell.column_span as usize).max(1);
            if r0 >= rows || c0 >= cols {
                continue;
            }
            let r_end = (r0 + rs).min(rows);
            let c_end = (c0 + cs).min(cols);
            let span_cols = c_end - c0;
            grid[r0][c0] = Slot::Origin(cell_idx);
            grid[r0][(c0 + 1)..c_end].fill(Slot::HorizontalSkip);
            for row_slots in &mut grid[(r0 + 1)..r_end] {
                row_slots[c0] = Slot::VerticalContinue {
                    col_span: span_cols,
                };
                for slot in &mut row_slots[(c0 + 1)..c_end] {
                    *slot = Slot::HorizontalSkip;
                }
            }
        }

        for (r, row_slots) in grid.iter().enumerate() {
            let header = if r < table.header_rows as usize {
                "<w:trPr><w:tblHeader/></w:trPr>"
            } else {
                ""
            };
            write!(self.document, "<w:tr>{header}")?;
            for (c, &slot) in row_slots.iter().enumerate() {
                match slot {
                    Slot::HorizontalSkip => continue,
                    Slot::Empty => {
                        let w = col_widths.get(c).copied().unwrap_or(720);
                        write!(
                            self.document,
                            "<w:tc><w:tcPr><w:tcW w:w=\"{w}\" w:type=\"dxa\"/></w:tcPr><w:p/></w:tc>"
                        )?;
                    }
                    Slot::VerticalContinue { col_span } => {
                        let w: u32 = col_widths
                            .get(c..c + col_span)
                            .unwrap_or_default()
                            .iter()
                            .copied()
                            .sum();
                        let span_xml = if col_span > 1 {
                            format!("<w:gridSpan w:val=\"{col_span}\"/>")
                        } else {
                            String::new()
                        };
                        write!(
                            self.document,
                            "<w:tc><w:tcPr><w:tcW w:w=\"{w}\" w:type=\"dxa\"/>{span_xml}\
                             <w:vMerge/></w:tcPr><w:p/></w:tc>"
                        )?;
                    }
                    Slot::Origin(cell_idx) => {
                        let cell = &table.cells[cell_idx];
                        let cs = ((cell.column_span as usize).max(1)).min(cols - c);
                        let rs = ((cell.row_span as usize).max(1)).min(rows - r);
                        let w: u32 = col_widths
                            .get(c..c + cs)
                            .unwrap_or_default()
                            .iter()
                            .copied()
                            .sum();
                        write!(
                            self.document,
                            "<w:tc><w:tcPr><w:tcW w:w=\"{w}\" w:type=\"dxa\"/>"
                        )?;
                        if cs > 1 {
                            write!(self.document, "<w:gridSpan w:val=\"{cs}\"/>")?;
                        }
                        if rs > 1 {
                            self.document.write_all(b"<w:vMerge w:val=\"restart\"/>")?;
                        }
                        self.document.write_all(b"</w:tcPr>")?;
                        let wrote = self.write_blocks(page, &cell.blocks, links, true)?;
                        if !wrote {
                            self.document.write_all(b"<w:p/>")?;
                        }
                        self.document.write_all(b"</w:tc>")?;
                    }
                }
            }
            self.document.write_all(b"</w:tr>\n")?;
        }
        self.document.write_all(b"</w:tbl>\n")?;
        Ok(())
    }

    fn write_support_parts(&mut self) -> Result<(), OutputError> {
        let mut has_png = false;
        let mut has_jpg = false;
        for (_, _, media) in self.images.entries() {
            has_png |= *media == "image/png";
            has_jpg |= *media == "image/jpeg";
        }
        let mut types = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
             <Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\n\
             <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\n\
             <Default Extension=\"xml\" ContentType=\"application/xml\"/>\n",
        );
        if has_png {
            types.push_str("<Default Extension=\"png\" ContentType=\"image/png\"/>\n");
        }
        if has_jpg {
            types.push_str("<Default Extension=\"jpg\" ContentType=\"image/jpeg\"/>\n");
        }
        types.push_str(
            "<Override PartName=\"/word/document.xml\" \
             ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/>\n\
             <Override PartName=\"/word/styles.xml\" \
             ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml\"/>\n\
             <Override PartName=\"/word/numbering.xml\" \
             ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml\"/>\n\
             <Override PartName=\"/docProps/core.xml\" \
             ContentType=\"application/vnd.openxmlformats-package.core-properties+xml\"/>\n\
             <Override PartName=\"/docProps/app.xml\" \
             ContentType=\"application/vnd.openxmlformats-officedocument.extended-properties+xml\"/>\n\
             </Types>\n",
        );
        self.zip
            .add("[Content_Types].xml", types.as_bytes(), ZipMethod::Deflate)?;

        let root_rels = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
             <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n\
             <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/>\n\
             <Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties\" Target=\"docProps/core.xml\"/>\n\
             <Relationship Id=\"rId3\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties\" Target=\"docProps/app.xml\"/>\n\
             </Relationships>\n";
        self.zip
            .add("_rels/.rels", root_rels.as_bytes(), ZipMethod::Deflate)?;

        let mut doc_rels = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
             <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n",
        );
        for rel in &self.rels {
            let mode = if rel.external {
                " TargetMode=\"External\""
            } else {
                ""
            };
            let _ = writeln!(
                doc_rels,
                "<Relationship Id=\"{}\" Type=\"{}\" Target=\"{}\"{mode}/>",
                rel.id,
                rel.rel_type,
                escape_attribute(&rel.target),
            );
        }
        doc_rels.push_str("</Relationships>\n");
        self.zip.add(
            "word/_rels/document.xml.rels",
            doc_rels.as_bytes(),
            ZipMethod::Deflate,
        )?;

        self.zip.add(
            "word/styles.xml",
            styles_xml(&self.info).as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip.add(
            "word/numbering.xml",
            numbering_xml(&self.ordered_lists).as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip.add(
            "docProps/core.xml",
            core_props_xml(&self.info).as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip.add(
            "docProps/app.xml",
            app_props_xml(self.page_count).as_bytes(),
            ZipMethod::Deflate,
        )?;
        Ok(())
    }
}

impl PageWriter for DocxWriter {
    fn set_info(&mut self, info: &DocumentInfo) {
        self.info = info.clone();
    }

    fn page(&mut self, page: &DisplayList, extras: &PageExtras) -> Result<(), OutputError> {
        let extracted = extract_page(page, &self.stext, &self.context)?;
        let bounds = page.bounds();
        let size = (
            pt_to_twips(bounds.width().max(72.0)),
            pt_to_twips(bounds.height().max(72.0)),
        );
        if let Some(prev_size) = self.last_page_size {
            if prev_size != size {
                let sect = self.sect_pr_xml(prev_size);
                writeln!(self.document, "<w:p><w:pPr>{sect}</w:pPr></w:p>")?;
            } else {
                self.document
                    .write_all(b"<w:p><w:r><w:br w:type=\"page\"/></w:r></w:p>\n")?;
            }
        }
        self.page_count += 1;
        let bookmark_id = self.page_count;
        writeln!(
            self.document,
            "<w:bookmarkStart w:id=\"{bookmark_id}\" w:name=\"page_{bookmark_id}\"/>\
             <w:bookmarkEnd w:id=\"{bookmark_id}\"/>"
        )?;
        self.last_page_size = Some(size);
        self.active_ordered_num = None;
        self.write_blocks(&extracted, extracted.blocks(), &extras.links, false)?;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), OutputError> {
        let final_size = self.last_page_size.unwrap_or((12_240, 15_840));
        let sect = self.sect_pr_xml(final_size);
        writeln!(self.document, "{sect}\n</w:body>\n</w:document>")?;
        let document = std::mem::replace(&mut self.document, ZipEntry::new(""));
        self.zip.append(document)?;
        self.write_support_parts()?;
        self.zip.finish()?;
        Ok(())
    }
}

fn styles_xml(info: &DocumentInfo) -> String {
    let lang = escape_attribute(doc_language(info));
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <w:styles xmlns:w=\"{W_NS}\">\n\
         <w:docDefaults><w:rPrDefault><w:rPr>\
         <w:rFonts w:ascii=\"Calibri\" w:hAnsi=\"Calibri\" w:eastAsia=\"Calibri\" w:cs=\"Calibri\"/>\
         <w:sz w:val=\"22\"/><w:szCs w:val=\"22\"/>\
         <w:lang w:val=\"{lang}\" w:bidi=\"ar-SA\"/>\
         </w:rPr></w:rPrDefault></w:docDefaults>\n\
         <w:style w:type=\"paragraph\" w:default=\"1\" w:styleId=\"Normal\">\
           <w:name w:val=\"Normal\"/>\
         </w:style>\n"
    );
    for (level, size) in [(1, 40), (2, 32), (3, 28), (4, 24), (5, 22), (6, 20)] {
        let _ = writeln!(
            xml,
            "<w:style w:type=\"paragraph\" w:styleId=\"Heading{level}\">\
               <w:name w:val=\"heading {level}\"/>\
               <w:basedOn w:val=\"Normal\"/>\
               <w:pPr><w:keepNext/><w:outlineLvl w:val=\"{}\"/></w:pPr>\
               <w:rPr><w:b/><w:sz w:val=\"{size}\"/><w:szCs w:val=\"{size}\"/></w:rPr>\
             </w:style>",
            level - 1,
        );
    }
    xml.push_str(
        "<w:style w:type=\"paragraph\" w:styleId=\"ListParagraph\">\
           <w:name w:val=\"List Paragraph\"/><w:basedOn w:val=\"Normal\"/>\
           <w:pPr><w:ind w:left=\"720\" w:hanging=\"360\"/></w:pPr>\
         </w:style>\n\
         <w:style w:type=\"paragraph\" w:styleId=\"Code\">\
           <w:name w:val=\"Code\"/><w:basedOn w:val=\"Normal\"/>\
           <w:rPr><w:rFonts w:ascii=\"Courier New\" w:hAnsi=\"Courier New\" \
           w:eastAsia=\"Courier New\" w:cs=\"Courier New\"/>\
           <w:sz w:val=\"20\"/><w:szCs w:val=\"20\"/></w:rPr>\
         </w:style>\n\
         <w:style w:type=\"paragraph\" w:styleId=\"Caption\">\
           <w:name w:val=\"Caption\"/><w:basedOn w:val=\"Normal\"/>\
           <w:rPr><w:i/><w:sz w:val=\"18\"/><w:szCs w:val=\"18\"/></w:rPr>\
         </w:style>\n\
         <w:style w:type=\"table\" w:styleId=\"TableGrid\">\
           <w:name w:val=\"Table Grid\"/>\
         </w:style>\n\
         </w:styles>\n",
    );
    xml
}

fn numbering_xml(ordered_lists: &[(usize, u32)]) -> String {
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <w:numbering xmlns:w=\"{W_NS}\">\n\
         <w:abstractNum w:abstractNumId=\"1\">\
           <w:lvl w:ilvl=\"0\">\
             <w:start w:val=\"1\"/><w:numFmt w:val=\"bullet\"/>\
             <w:lvlText w:val=\"\u{2022}\"/><w:lvlJc w:val=\"left\"/>\
             <w:pPr><w:ind w:left=\"720\" w:hanging=\"360\"/></w:pPr>\
           </w:lvl>\
         </w:abstractNum>\n\
         <w:abstractNum w:abstractNumId=\"2\">\
           <w:lvl w:ilvl=\"0\">\
             <w:start w:val=\"1\"/><w:numFmt w:val=\"decimal\"/>\
             <w:lvlText w:val=\"%1.\"/><w:lvlJc w:val=\"left\"/>\
             <w:pPr><w:ind w:left=\"720\" w:hanging=\"360\"/></w:pPr>\
           </w:lvl>\
         </w:abstractNum>\n\
         <w:num w:numId=\"1\"><w:abstractNumId w:val=\"1\"/></w:num>\n"
    );
    for &(num_id, start) in ordered_lists {
        let _ = writeln!(
            xml,
            "<w:num w:numId=\"{num_id}\"><w:abstractNumId w:val=\"2\"/>\
             <w:lvlOverride w:ilvl=\"0\"><w:startOverride w:val=\"{start}\"/></w:lvlOverride>\
             </w:num>"
        );
    }
    xml.push_str("</w:numbering>\n");
    xml
}

fn core_props_xml(info: &DocumentInfo) -> String {
    let modified = escape_text(modified_timestamp(info));
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <cp:coreProperties \
         xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:dcterms=\"http://purl.org/dc/terms/\" \
         xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">\n",
    );
    let _ = writeln!(
        xml,
        "<dc:title>{}</dc:title>",
        escape_text(doc_title(info, ""))
    );
    if let Some(author) = &info.author {
        let _ = writeln!(xml, "<dc:creator>{}</dc:creator>", escape_text(author));
    }
    if let Some(subject) = &info.subject {
        let _ = writeln!(xml, "<dc:subject>{}</dc:subject>", escape_text(subject));
    }
    if let Some(keywords) = &info.keywords {
        let _ = writeln!(xml, "<cp:keywords>{}</cp:keywords>", escape_text(keywords));
    }
    let _ = writeln!(
        xml,
        "<dc:language>{}</dc:language>\n\
         <dcterms:created xsi:type=\"dcterms:W3CDTF\">{modified}</dcterms:created>\n\
         <dcterms:modified xsi:type=\"dcterms:W3CDTF\">{modified}</dcterms:modified>\n\
         </cp:coreProperties>",
        escape_text(doc_language(info)),
    );
    xml
}

fn app_props_xml(pages: usize) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <Properties xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/extended-properties\">\n\
         <Application>RuPDF</Application>\n\
         <Pages>{pages}</Pages>\n\
         </Properties>\n"
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_core::archive;
    use rupdf_core::xml::Document;
    use rupdf_core::{Matrix, Path, Point, Quad, Rect};
    use rupdf_display::{
        Destination, DisplayList, Event, Link, LinkTarget, Paint, StrokeStyle, Text, TextFont,
        TextSpan,
    };
    use rupdf_font::WritingMode;

    use super::*;
    use crate::picture::tests::two_pixels;
    use crate::webfont::tests::proportional;
    use crate::{OutputFormat, WriterOptions, create_writer};

    fn span(font: &rupdf_font::Font, text: &str, x: f32, y: f32, size: f32, bidi: u8) -> TextSpan {
        let mut span = TextSpan::new(
            TextFont::Font(font.clone()),
            Matrix::scale(size, -size),
            WritingMode::Horizontal,
        );
        span.bidi_level = bidi;
        let mut cursor = x;
        for ch in text.chars() {
            let mut buf = [0; 4];
            let id = font.glyph_for_char(ch);
            let adv = id.map_or(0.6, |g| font.advance(g, WritingMode::Horizontal));
            span.push(
                id,
                Point::new(cursor, y),
                adv,
                u32::from(ch),
                ch.encode_utf8(&mut buf),
            );
            cursor += adv * size;
        }
        span
    }

    fn rich_page() -> (DisplayList, PageExtras) {
        let font = proportional(
            "TestFont",
            1000.0,
            " ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789.-•\u{05D0}\u{05D1}\u{05D2}",
        );
        let mut b = DisplayList::builder(Rect::new(0.0, 0.0, 400.0, 500.0));
        // Heading + body + bullet + RTL line.
        for &(text, x, y, size, bidi) in &[
            ("Chapter One", 30.0, 40.0, 22.0, 0),
            ("Visit Example", 30.0, 80.0, 12.0, 0),
            ("\u{2022} First bullet", 30.0, 110.0, 12.0, 0),
            ("\u{05D0}\u{05D1}\u{05D2}", 30.0, 140.0, 12.0, 1),
        ] {
            b.push(Event::FillText {
                text: Arc::new(Text {
                    spans: vec![span(&font, text, x, y, size, bidi)],
                }),
                transform: Matrix::IDENTITY,
                paint: Paint::rgb(0.1, 0.2, 0.3),
            });
        }
        // Embedded image.
        b.push(Event::FillImage {
            image: two_pixels(false, None),
            transform: Matrix::new(40.0, 0.0, 0.0, 20.0, 30.0, 160.0),
            alpha: 1.0,
            params: Default::default(),
        });
        // 2x2 ruled table with a horizontally merged header row.
        let style = Arc::new(StrokeStyle {
            width: 1.0,
            ..StrokeStyle::default()
        });
        for &y in &[220.0, 250.0, 280.0] {
            let mut p = Path::new();
            p.move_to(Point::new(30.0, y));
            p.line_to(Point::new(230.0, y));
            b.push(Event::StrokePath {
                path: Arc::new(p),
                style: Arc::clone(&style),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }
        for &(x, y0, y1) in &[
            (30.0, 220.0, 280.0),
            (130.0, 250.0, 280.0),
            (230.0, 220.0, 280.0),
        ] {
            let mut p = Path::new();
            p.move_to(Point::new(x, y0));
            p.line_to(Point::new(x, y1));
            b.push(Event::StrokePath {
                path: Arc::new(p),
                style: Arc::clone(&style),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }
        for &(text, x, y) in &[
            ("Merged", 50.0, 240.0),
            ("Left", 40.0, 270.0),
            ("Right", 140.0, 270.0),
        ] {
            b.push(Event::FillText {
                text: Arc::new(Text {
                    spans: vec![span(&font, text, x, y, 12.0, 0)],
                }),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }
        let extras = PageExtras {
            links: vec![
                Link {
                    areas: vec![Quad::from_rect(Rect::new(25.0, 65.0, 200.0, 90.0))],
                    target: LinkTarget::Uri("https://example.org".to_owned()),
                    description: None,
                },
                Link {
                    areas: vec![Quad::from_rect(Rect::new(25.0, 20.0, 200.0, 50.0))],
                    target: LinkTarget::Internal(Destination::page_top(1)),
                    description: None,
                },
            ],
        };
        (b.finish(), extras)
    }

    #[test]
    fn docx_flow_and_frames_produce_valid_deterministic_packages() {
        let (page1, extras1) = rich_page();
        let page2 = DisplayList::builder(Rect::new(0.0, 0.0, 500.0, 300.0)).finish();
        for mode in ["mode=flow", "mode=frames"] {
            let make = || {
                let (sink, buffer) = Sink::memory();
                let options = WriterOptions::parse(mode).expect("valid");
                let mut writer = create_writer(OutputFormat::Docx, options, sink).expect("writer");
                let info = DocumentInfo {
                    title: Some("Spec Doc".to_owned()),
                    ..DocumentInfo::default()
                };
                writer.set_info(&info);
                writer.add_page_with(&page1, &extras1).expect("page 1");
                writer.add_page(&page2).expect("page 2");
                writer.finish().expect("finish");
                buffer.take()
            };
            let bytes = make();
            assert_eq!(bytes, make(), "deterministic {mode}");
            let zip = archive::open(bytes.into()).expect("ZIP archive");
            for name in zip.names() {
                if name.ends_with(".xml") || name.ends_with(".rels") {
                    let xml = zip.read(&name, 4 << 20).expect("entry");
                    assert!(Document::parse(&xml).is_ok(), "{mode}: invalid XML {name}");
                }
            }
            let doc_xml = String::from_utf8(zip.read("word/document.xml", 4 << 20).expect("doc"))
                .expect("UTF-8");
            assert!(doc_xml.contains("<w:bidi/>"), "{mode}: RTL missing");
            assert!(
                !doc_xml.contains("<w:jc w:val=\"right\"/>"),
                "{mode}: natural RTL paragraph must not force w:jc right"
            );
            assert!(
                doc_xml.contains("w:eastAsia=\"TestFont\""),
                "{mode}: East Asian font attribute missing"
            );
            assert!(
                doc_xml.contains("<w:hyperlink"),
                "{mode}: hyperlink missing"
            );
            assert!(doc_xml.contains("<w:drawing>"), "{mode}: image missing");
            assert!(
                doc_xml.contains("<w:gridSpan w:val=\"2\"/>"),
                "{mode}: merged cell missing"
            );
            assert!(doc_xml.contains("w:name=\"page_1\"") && doc_xml.contains("w:name=\"page_2\""));
            if mode == "mode=frames" {
                assert!(doc_xml.contains("<w:framePr "), "framePr missing");
                assert!(doc_xml.contains("<wp:anchor "), "floating anchor missing");
            } else {
                assert!(
                    doc_xml.contains("<w:pStyle w:val=\"Heading"),
                    "heading missing"
                );
                assert!(
                    doc_xml.contains("<w:numId w:val=\"1\"/>"),
                    "bullet list missing"
                );
            }
        }
    }

    #[test]
    fn docx_remaps_internal_links_for_page_subsets_and_drops_excluded_targets() {
        let font = proportional(
            "LinkFont",
            1000.0,
            " ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
        );
        let mut b = DisplayList::builder(Rect::new(0.0, 0.0, 300.0, 200.0));
        b.push(Event::FillText {
            text: Arc::new(Text {
                spans: vec![span(&font, "InsideLink", 20.0, 40.0, 12.0, 0)],
            }),
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.0),
        });
        b.push(Event::FillText {
            text: Arc::new(Text {
                spans: vec![span(&font, "OutsideLink", 20.0, 90.0, 12.0, 0)],
            }),
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.0),
        });
        let extras = PageExtras {
            links: vec![
                Link {
                    areas: vec![Quad::from_rect(Rect::new(15.0, 25.0, 160.0, 50.0))],
                    target: LinkTarget::Internal(Destination::page_top(7)),
                    description: None,
                },
                Link {
                    areas: vec![Quad::from_rect(Rect::new(15.0, 75.0, 160.0, 100.0))],
                    target: LinkTarget::Internal(Destination::page_top(2)),
                    description: None,
                },
            ],
        };
        let page = b.finish();

        // Converting pages 5..=10 (0-based 4..=9 -> output 0..=5, i.e., 1-based `page_1..=page_6`):
        // source page 7 -> output index 3 -> `page_4`; source page 2 -> `usize::MAX` -> dropped.
        let mut map = [usize::MAX; 12];
        for (out_idx, src_idx) in (4..10).enumerate() {
            map[src_idx] = out_idx;
        }
        let (sink, buffer) = Sink::memory();
        let options = WriterOptions::default().with_page_map(Some(&map));
        let mut writer = create_writer(OutputFormat::Docx, options, sink).expect("writer");
        writer.add_page_with(&page, &extras).expect("page");
        writer.finish().expect("finish");

        let zip = archive::open(buffer.take().into()).expect("ZIP");
        let doc_xml =
            String::from_utf8(zip.read("word/document.xml", 4 << 20).expect("doc")).expect("UTF-8");
        assert!(doc_xml.contains("w:anchor=\"page_4\""), "{doc_xml}");
        assert!(!doc_xml.contains("w:anchor=\"page_3\""), "{doc_xml}");
        assert!(!doc_xml.contains("w:anchor=\"page_8\""), "{doc_xml}");
        assert!(doc_xml.contains("OutsideLink"), "{doc_xml}");
    }
}
