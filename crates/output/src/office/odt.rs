//! `OpenDocument` Text (`.odt`, OASIS ODF 1.3) writer.
//!
//! Supports both flowing layout (`mode=flow`, default) and exact-position frames (`mode=frames`),
//! with headings, lists, merged-cell tables, embedded images, hyperlinks, page sizes/breaks, and
//! right-to-left text.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write;

use rupdf_core::number::format_real_f32 as num;
use rupdf_core::options::Options;
use rupdf_core::xml::{escape_attribute, escape_text};
use rupdf_core::{ColorRgba8, Rect};
use rupdf_display::{DisplayList, Link};
use rupdf_stext::{
    Block, BlockContent, ImageBlock, StextOptions, Style, Table, TextBlock, TextPage, TextRole,
};

use super::common::{
    ImageStore, LayoutMode, ListMarker, ResolvedLink, Run, build_runs, detect_list_marker,
    doc_language, doc_title, extract_page, hex_hash, image_bounds, is_rtl_chars,
    modified_timestamp, running_chars, take_layout_mode, take_semantic_stext,
};
use crate::pages::{Context, DocumentInfo, PageExtras, PageWriter};
use crate::{OutputError, Sink, ZipMethod, ZipWriter};

const ODT_MIME: &[u8] = b"application/vnd.oasis.opendocument.text";

/// Distinct span style key for deduplicating automatic `<style:style style:family="text">`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TextStyleKey {
    font: String,
    size_tenths: u32,
    color: [u8; 3],
    style_bits: u16,
}

/// Distinct paragraph style key for automatic `<style:style style:family="paragraph">`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ParaStyleKey {
    parent: &'static str,
    rtl: bool,
    page_break: bool,
    master_page: Option<String>,
}

struct OdtWriter {
    mode: LayoutMode,
    stext: StextOptions,
    context: Context,
    info: DocumentInfo,
    zip: ZipWriter<Box<dyn Write + Send>>,
    images: ImageStore,
    body: String,
    text_styles: HashMap<TextStyleKey, String>,
    text_style_defs: Vec<(String, TextStyleKey)>,
    para_styles: HashMap<ParaStyleKey, String>,
    para_style_defs: Vec<(String, ParaStyleKey)>,
    col_style_defs: Vec<(String, f32)>,
    /// Distinct page sizes `(width_tenths_pt, height_tenths_pt)` -> master page name.
    page_layouts: Vec<(String, String, f32, f32)>,
    last_master: Option<String>,
    pending_break: bool,
    pending_master: Option<String>,
    page_count: usize,
    next_table: usize,
    next_frame: usize,
}

pub(super) fn writer(
    options: &mut Options,
    context: Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    let mode = take_layout_mode(options)?;
    let stext = take_semantic_stext(options, false)?;
    let mut zip = ZipWriter::new(sink.into_single()?);
    // ODF 1.3 Part 2 §3.3 requires `mimetype` as the first entry, stored uncompressed.
    zip.add("mimetype", ODT_MIME, ZipMethod::Stored)?;
    Ok(Box::new(OdtWriter {
        mode,
        stext,
        context,
        info: DocumentInfo::default(),
        zip,
        images: ImageStore::new("Pictures"),
        body: String::new(),
        text_styles: HashMap::new(),
        text_style_defs: Vec::new(),
        para_styles: HashMap::new(),
        para_style_defs: Vec::new(),
        col_style_defs: Vec::new(),
        page_layouts: Vec::new(),
        last_master: None,
        pending_break: false,
        pending_master: None,
        page_count: 0,
        next_table: 0,
        next_frame: 0,
    }))
}

impl OdtWriter {
    fn master_for_size(&mut self, width_pt: f32, height_pt: f32) -> String {
        let w = width_pt.max(72.0);
        let h = height_pt.max(72.0);
        if let Some((_, master, _, _)) = self
            .page_layouts
            .iter()
            .find(|(_, _, pw, ph)| (*pw - w).abs() < 0.5 && (*ph - h).abs() < 0.5)
        {
            return master.clone();
        }
        let idx = self.page_layouts.len() + 1;
        let layout = format!("pm{idx}");
        let master = if idx == 1 {
            "Standard".to_owned()
        } else {
            format!("PageSize{idx}")
        };
        self.page_layouts.push((layout, master.clone(), w, h));
        master
    }

    fn text_style(&mut self, run: &Run) -> String {
        let key = TextStyleKey {
            font: run.font.clone(),
            size_tenths: (run.size_pt * 10.0).round() as u32,
            color: [run.color.r, run.color.g, run.color.b],
            style_bits: run.style.bits(),
        };
        if let Some(name) = self.text_styles.get(&key) {
            return name.clone();
        }
        let name = format!("T{}", self.text_style_defs.len() + 1);
        self.text_styles.insert(key.clone(), name.clone());
        self.text_style_defs.push((name.clone(), key));
        name
    }

    fn para_style(&mut self, parent: &'static str, rtl: bool) -> String {
        let page_break = std::mem::take(&mut self.pending_break);
        let master_page = self.pending_master.take();
        let key = ParaStyleKey {
            parent,
            rtl,
            page_break,
            master_page,
        };
        if let Some(name) = self.para_styles.get(&key) {
            return name.clone();
        }
        let name = format!("P{}", self.para_style_defs.len() + 1);
        self.para_styles.insert(key.clone(), name.clone());
        self.para_style_defs.push((name.clone(), key));
        name
    }

    fn flush_pending_break(&mut self) {
        if self.pending_break || self.pending_master.is_some() {
            let style = self.para_style("Text_20_body", false);
            let _ = writeln!(self.body, "<text:p text:style-name=\"{style}\"/>");
        }
    }

    fn write_blocks(
        &mut self,
        page: &TextPage,
        blocks: &[Block],
        links: &[Link],
        in_table: bool,
    ) -> Result<(), OutputError> {
        let bounds = page.bounds();
        let mut open_list: Option<&'static str> = None;

        for block in blocks {
            let list_item = match &block.content {
                BlockContent::Text(text)
                    if text.role == TextRole::ListItem
                        && (self.mode == LayoutMode::Flow || in_table) =>
                {
                    Some(text)
                }
                BlockContent::Vector(_) => continue,
                _ => None,
            };
            let marker = list_item.and_then(|text| {
                let chars = running_chars(page, page.block_lines(text));
                detect_list_marker(&chars)
            });
            let needed_list = list_item.map(|_| match marker {
                Some((ListMarker::Number(_), _)) => "ListNumber",
                _ => "ListBullet",
            });
            if open_list != needed_list {
                if open_list.is_some() {
                    self.body.push_str("</text:list>\n");
                }
                if let Some(list_style) = needed_list {
                    self.flush_pending_break();
                    let _ = writeln!(self.body, "<text:list text:style-name=\"{list_style}\">");
                }
                open_list = needed_list;
            }

            match (&block.content, list_item) {
                (_, Some(item)) => {
                    let chars = running_chars(page, page.block_lines(item));
                    let skip = match marker {
                        Some((ListMarker::Bullet | ListMarker::Number(_), n)) => n,
                        _ => 0,
                    };
                    let slice = chars.get(skip..).unwrap_or_default();
                    let style = self.para_style("Text_20_body", is_rtl_chars(slice));
                    let runs = build_runs(page, slice, links, self.context.page_map());
                    let _ = write!(
                        self.body,
                        "<text:list-item><text:p text:style-name=\"{style}\">"
                    );
                    self.write_runs(&runs);
                    self.body.push_str("</text:p></text:list-item>\n");
                }
                (BlockContent::Text(text), None) => {
                    if self.mode == LayoutMode::Frames && !in_table {
                        self.write_framed_text(page, text, bounds, links);
                    } else {
                        self.write_flow_text(page, text, links);
                    }
                }
                (BlockContent::Image(image), None) => {
                    self.write_image(image, bounds, in_table)?;
                }
                (BlockContent::Grid(table), None) => {
                    self.write_table(page, table, links)?;
                }
                (BlockContent::Structure(structure), None) => {
                    self.write_blocks(page, &structure.children, links, in_table)?;
                }
                _ => {}
            }
        }
        if open_list.is_some() {
            self.body.push_str("</text:list>\n");
        }
        Ok(())
    }

    fn write_flow_text(&mut self, page: &TextPage, block: &TextBlock, links: &[Link]) {
        let lines = page.block_lines(block);
        if lines.is_empty() {
            return;
        }
        if block.role == TextRole::Code {
            let rtl = is_rtl_chars(page.line_chars(&lines[0]));
            let style = self.para_style("Preformatted_20_Text", rtl);
            let _ = write!(self.body, "<text:p text:style-name=\"{style}\">");
            for (idx, line) in lines.iter().enumerate() {
                if idx > 0 {
                    self.body.push_str("<text:line-break/>");
                }
                let runs = build_runs(page, page.line_chars(line), links, self.context.page_map());
                self.write_runs(&runs);
            }
            self.body.push_str("</text:p>\n");
            return;
        }

        let chars = running_chars(page, lines);
        let rtl = is_rtl_chars(&chars);
        let runs = build_runs(page, &chars, links, self.context.page_map());
        match block.role {
            TextRole::Heading(level) => {
                let level = level.clamp(1, 6);
                let parent = match level {
                    1 => "Heading_20_1",
                    2 => "Heading_20_2",
                    3 => "Heading_20_3",
                    4 => "Heading_20_4",
                    5 => "Heading_20_5",
                    _ => "Heading_20_6",
                };
                let style = self.para_style(parent, rtl);
                let _ = write!(
                    self.body,
                    "<text:h text:style-name=\"{style}\" text:outline-level=\"{level}\">"
                );
                self.write_runs(&runs);
                self.body.push_str("</text:h>\n");
            }
            _ => {
                let style = self.para_style("Text_20_body", rtl);
                let _ = write!(self.body, "<text:p text:style-name=\"{style}\">");
                self.write_runs(&runs);
                self.body.push_str("</text:p>\n");
            }
        }
    }

    fn write_framed_text(
        &mut self,
        page: &TextPage,
        block: &TextBlock,
        page_bounds: Rect,
        links: &[Link],
    ) {
        self.flush_pending_break();
        for line in page.block_lines(block) {
            let chars = page.line_chars(line);
            if chars.is_empty() {
                continue;
            }
            self.next_frame += 1;
            let frame_name = format!("Frame{}", self.next_frame);
            let x = (line.bbox.x0 - page_bounds.x0).max(0.0);
            let y = (line.bbox.y0 - page_bounds.y0).max(0.0);
            let w = line.bbox.width().max(12.0) + 4.0;
            let h = line.bbox.height().max(line.size);
            let style = self.para_style("Text_20_body", is_rtl_chars(chars));
            let runs = build_runs(page, chars, links, self.context.page_map());
            let _ = write!(
                self.body,
                "<draw:frame draw:style-name=\"fr1\" draw:name=\"{frame_name}\" \
                 text:anchor-type=\"page\" text:anchor-page-number=\"{}\" \
                 svg:x=\"{}pt\" svg:y=\"{}pt\" svg:width=\"{}pt\" svg:height=\"{}pt\">\
                 <draw:text-box><text:p text:style-name=\"{style}\">",
                self.page_count,
                num(x),
                num(y),
                num(w),
                num(h),
            );
            self.write_runs(&runs);
            self.body
                .push_str("</text:p></draw:text-box></draw:frame>\n");
        }
    }

    fn write_runs(&mut self, runs: &[Run]) {
        let mut index = 0;
        while let Some(first) = runs.get(index) {
            let link = first.link.clone();
            let mut end = index + 1;
            while runs.get(end).is_some_and(|r| r.link == link) {
                end += 1;
            }
            let group = &runs[index..end];
            let href = match &link {
                Some(ResolvedLink::External(uri)) => Some(uri.clone()),
                Some(ResolvedLink::InternalPage(p)) => Some(format!("#page_{p}")),
                None => None,
            };
            if let Some(href) = &href {
                let _ = write!(
                    self.body,
                    "<text:a xlink:type=\"simple\" xlink:href=\"{}\">",
                    escape_attribute(href)
                );
            }
            for run in group {
                let style = self.text_style(run);
                let _ = write!(
                    self.body,
                    "<text:span text:style-name=\"{style}\">{}</text:span>",
                    odf_text(&run.text),
                );
            }
            if href.is_some() {
                self.body.push_str("</text:a>");
            }
            index = end;
        }
    }

    fn write_image(
        &mut self,
        block: &ImageBlock,
        page_bounds: Rect,
        in_table: bool,
    ) -> Result<(), OutputError> {
        let stored = self.images.add_block(block, &self.context, &mut self.zip)?;
        self.next_frame += 1;
        let name = format!("Image{}", self.next_frame);
        let desc = block
            .alternate
            .as_deref()
            .filter(|d| !d.is_empty())
            .map(|d| format!("<svg:desc>{}</svg:desc>", escape_text(d)))
            .unwrap_or_default();
        if self.mode == LayoutMode::Frames && !in_table {
            self.flush_pending_break();
            let rect = image_bounds(block);
            let _ = writeln!(
                self.body,
                "<draw:frame draw:style-name=\"fr1\" draw:name=\"{name}\" \
                 text:anchor-type=\"page\" text:anchor-page-number=\"{}\" \
                 svg:x=\"{}pt\" svg:y=\"{}pt\" svg:width=\"{}pt\" svg:height=\"{}pt\">\
                 <draw:image xlink:href=\"{}\" xlink:type=\"simple\" xlink:show=\"embed\" \
                 xlink:actuate=\"onLoad\"/>{desc}</draw:frame>",
                self.page_count,
                num((rect.x0 - page_bounds.x0).max(0.0)),
                num((rect.y0 - page_bounds.y0).max(0.0)),
                num(stored.width_pt),
                num(stored.height_pt),
                escape_attribute(&stored.zip_path),
            );
        } else {
            let p_style = self.para_style("Text_20_body", false);
            let _ = writeln!(
                self.body,
                "<text:p text:style-name=\"{p_style}\">\
                 <draw:frame draw:style-name=\"fr1\" draw:name=\"{name}\" \
                 text:anchor-type=\"as-char\" svg:width=\"{}pt\" svg:height=\"{}pt\">\
                 <draw:image xlink:href=\"{}\" xlink:type=\"simple\" xlink:show=\"embed\" \
                 xlink:actuate=\"onLoad\"/>{desc}</draw:frame></text:p>",
                num(stored.width_pt),
                num(stored.height_pt),
                escape_attribute(&stored.zip_path),
            );
        }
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
        self.flush_pending_break();
        self.next_table += 1;
        let table_name = format!("Table{}", self.next_table);
        let _ = writeln!(
            self.body,
            "<table:table table:name=\"{table_name}\" table:style-name=\"Tbl1\">"
        );
        for window in table.column_edges.windows(2) {
            let col_style = format!("Col{}", self.col_style_defs.len() + 1);
            self.col_style_defs
                .push((col_style.clone(), (window[1] - window[0]).max(20.0)));
            let _ = writeln!(
                self.body,
                "<table:table-column table:style-name=\"{col_style}\"/>"
            );
        }

        #[derive(Clone, Copy)]
        enum Slot {
            Origin(usize),
            Covered,
            Empty,
        }
        let mut grid = vec![vec![Slot::Empty; cols]; rows];
        for (idx, cell) in table.cells.iter().enumerate() {
            let r0 = cell.row as usize;
            let c0 = cell.column as usize;
            let rs = (cell.row_span as usize).max(1);
            let cs = (cell.column_span as usize).max(1);
            if r0 >= rows || c0 >= cols {
                continue;
            }
            let r_end = (r0 + rs).min(rows);
            let c_end = (c0 + cs).min(cols);
            for row_slots in &mut grid[r0..r_end] {
                row_slots[c0..c_end].fill(Slot::Covered);
            }
            grid[r0][c0] = Slot::Origin(idx);
        }

        let header_rows = (table.header_rows as usize).min(rows);
        for (r, row_slots) in grid.iter().enumerate() {
            if r == 0 && header_rows > 0 {
                self.body.push_str("<table:table-header-rows>\n");
            }
            self.body.push_str("<table:table-row>");
            for &slot in row_slots {
                match slot {
                    Slot::Covered => self.body.push_str("<table:covered-table-cell/>"),
                    Slot::Empty => {
                        self.body
                            .push_str("<table:table-cell table:style-name=\"Cell1\"><text:p/></table:table-cell>");
                    }
                    Slot::Origin(idx) => {
                        let cell = &table.cells[idx];
                        let cs = (cell.column_span as usize).max(1);
                        let rs = (cell.row_span as usize).max(1);
                        self.body
                            .push_str("<table:table-cell table:style-name=\"Cell1\"");
                        if cs > 1 {
                            let _ = write!(self.body, " table:number-columns-spanned=\"{cs}\"");
                        }
                        if rs > 1 {
                            let _ = write!(self.body, " table:number-rows-spanned=\"{rs}\"");
                        }
                        self.body.push('>');
                        if cell.blocks.is_empty() {
                            self.body.push_str("<text:p/>");
                        } else {
                            self.write_blocks(page, &cell.blocks, links, true)?;
                        }
                        self.body.push_str("</table:table-cell>");
                    }
                }
            }
            self.body.push_str("</table:table-row>\n");
            if header_rows > 0 && r + 1 == header_rows {
                self.body.push_str("</table:table-header-rows>\n");
            }
        }
        self.body.push_str("</table:table>\n");
        Ok(())
    }

    fn content_xml(&self) -> String {
        let mut xml = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <office:document-content \
             xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" \
             xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" \
             xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\" \
             xmlns:table=\"urn:oasis:names:tc:opendocument:xmlns:table:1.0\" \
             xmlns:draw=\"urn:oasis:names:tc:opendocument:xmlns:drawing:1.0\" \
             xmlns:fo=\"urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0\" \
             xmlns:xlink=\"http://www.w3.org/1999/xlink\" \
             xmlns:svg=\"urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0\" \
             office:version=\"1.3\">\n\
             <office:automatic-styles>\n\
             <style:style style:name=\"fr1\" style:family=\"graphic\">\
               <style:graphic-properties fo:border=\"none\" fo:padding=\"0pt\"/>\
             </style:style>\n\
             <style:style style:name=\"Tbl1\" style:family=\"table\">\
               <style:table-properties table:border-model=\"collapsing\"/>\
             </style:style>\n\
             <style:style style:name=\"Cell1\" style:family=\"table-cell\">\
               <style:table-cell-properties fo:border=\"0.5pt solid #bfbfbf\" fo:padding=\"3pt\"/>\
             </style:style>\n",
        );
        for (name, width) in &self.col_style_defs {
            let _ = writeln!(
                xml,
                "<style:style style:name=\"{name}\" style:family=\"table-column\">\
                 <style:table-column-properties style:column-width=\"{}pt\"/></style:style>",
                num(*width)
            );
        }
        for (name, key) in &self.para_style_defs {
            let master = key
                .master_page
                .as_deref()
                .map(|m| format!(" style:master-page-name=\"{m}\""))
                .unwrap_or_default();
            let _ = write!(
                xml,
                "<style:style style:name=\"{name}\" style:family=\"paragraph\" \
                 style:parent-style-name=\"{}\"{master}><style:paragraph-properties",
                key.parent
            );
            if key.page_break && key.master_page.is_none() {
                xml.push_str(" fo:break-before=\"page\"");
            }
            if key.rtl {
                xml.push_str(" style:writing-mode=\"rl-tb\"");
            }
            xml.push_str("/></style:style>\n");
        }
        for (name, key) in &self.text_style_defs {
            let size = num(key.size_tenths as f32 / 10.0);
            let font = escape_attribute(&key.font);
            let _ = write!(
                xml,
                "<style:style style:name=\"{name}\" style:family=\"text\">\
                 <style:text-properties fo:font-family=\"{font}\" \
                 style:font-family-complex=\"{font}\" fo:font-size=\"{size}pt\" \
                 style:font-size-complex=\"{size}pt\""
            );
            if key.style_bits & Style::BOLD.bits() != 0 {
                xml.push_str(" fo:font-weight=\"bold\" style:font-weight-complex=\"bold\"");
            }
            if key.style_bits & Style::ITALIC.bits() != 0 {
                xml.push_str(" fo:font-style=\"italic\" style:font-style-complex=\"italic\"");
            }
            if key.style_bits & Style::UNDERLINE.bits() != 0 {
                xml.push_str(
                    " style:text-underline-style=\"solid\" style:text-underline-width=\"auto\" \
                     style:text-underline-color=\"font-color\"",
                );
            }
            if key.style_bits & Style::STRIKEOUT.bits() != 0 {
                xml.push_str(" style:text-line-through-style=\"solid\"");
            }
            if key.style_bits & Style::HIGHLIGHT.bits() != 0 {
                xml.push_str(" fo:background-color=\"#ffff00\"");
            }
            if key.style_bits & Style::SUPERSCRIPT.bits() != 0 {
                xml.push_str(" style:text-position=\"super 65%\"");
            } else if key.style_bits & Style::SUBSCRIPT.bits() != 0 {
                xml.push_str(" style:text-position=\"sub 65%\"");
            }
            let color = ColorRgba8::rgb(key.color[0], key.color[1], key.color[2]);
            if color != ColorRgba8::BLACK {
                let _ = write!(xml, " fo:color=\"{}\"", hex_hash(color));
            }
            xml.push_str("/></style:style>\n");
        }
        xml.push_str("</office:automatic-styles>\n<office:body><office:text>\n");
        xml.push_str(&self.body);
        xml.push_str("</office:text></office:body>\n</office:document-content>\n");
        xml
    }

    fn styles_xml(&self) -> String {
        let margin = if self.mode == LayoutMode::Frames {
            "0pt"
        } else {
            "36pt"
        };
        let layouts = if self.page_layouts.is_empty() {
            vec![("pm1".to_owned(), "Standard".to_owned(), 612.0, 792.0)]
        } else {
            self.page_layouts.clone()
        };
        let mut xml = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <office:document-styles \
             xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" \
             xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" \
             xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\" \
             xmlns:fo=\"urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0\" \
             office:version=\"1.3\">\n\
             <office:styles>\n\
             <style:style style:name=\"Text_20_body\" style:family=\"paragraph\">\
               <style:text-properties fo:font-family=\"Liberation Sans\" fo:font-size=\"11pt\"/>\
             </style:style>\n\
             <style:style style:name=\"Preformatted_20_Text\" style:family=\"paragraph\">\
               <style:text-properties fo:font-family=\"Liberation Mono\" fo:font-size=\"10pt\"/>\
             </style:style>\n",
        );
        for (level, size) in [(1, 20), (2, 16), (3, 14), (4, 12), (5, 11), (6, 10)] {
            let _ = writeln!(
                xml,
                "<style:style style:name=\"Heading_20_{level}\" style:family=\"paragraph\" \
                 style:default-outline-level=\"{level}\">\
                 <style:text-properties fo:font-weight=\"bold\" fo:font-size=\"{size}pt\"/>\
                 </style:style>"
            );
        }
        xml.push_str(
            "<text:list-style style:name=\"ListBullet\">\
               <text:list-level-style-bullet text:level=\"1\" text:bullet-char=\"\u{2022}\">\
                 <style:list-level-properties text:space-before=\"18pt\" text:min-label-width=\"12pt\"/>\
               </text:list-level-style-bullet>\
             </text:list-style>\n\
             <text:list-style style:name=\"ListNumber\">\
               <text:list-level-style-number text:level=\"1\" style:num-suffix=\".\" style:num-format=\"1\">\
                 <style:list-level-properties text:space-before=\"18pt\" text:min-label-width=\"14pt\"/>\
               </text:list-level-style-number>\
             </text:list-style>\n\
             </office:styles>\n<office:automatic-styles>\n",
        );
        for (layout, _, w, h) in &layouts {
            let orient = if w > h { "landscape" } else { "portrait" };
            let _ = writeln!(
                xml,
                "<style:page-layout style:name=\"{layout}\">\
                 <style:page-layout-properties fo:page-width=\"{}pt\" fo:page-height=\"{}pt\" \
                 style:print-orientation=\"{orient}\" fo:margin-top=\"{margin}\" \
                 fo:margin-bottom=\"{margin}\" fo:margin-left=\"{margin}\" fo:margin-right=\"{margin}\"/>\
                 </style:page-layout>",
                num(*w),
                num(*h),
            );
        }
        xml.push_str("</office:automatic-styles>\n<office:master-styles>\n");
        for (layout, master, _, _) in &layouts {
            let _ = writeln!(
                xml,
                "<style:master-page style:name=\"{master}\" style:page-layout-name=\"{layout}\"/>"
            );
        }
        xml.push_str("</office:master-styles>\n</office:document-styles>\n");
        xml
    }

    fn meta_xml(&self) -> String {
        let mut xml = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <office:document-meta \
             xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" \
             xmlns:meta=\"urn:oasis:names:tc:opendocument:xmlns:meta:1.0\" \
             xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
             office:version=\"1.3\">\n<office:meta>\n\
             <meta:generator>RuPDF</meta:generator>\n",
        );
        let _ = writeln!(
            xml,
            "<dc:title>{}</dc:title>",
            escape_text(doc_title(&self.info, ""))
        );
        if let Some(author) = &self.info.author {
            let _ = writeln!(xml, "<dc:creator>{}</dc:creator>", escape_text(author));
        }
        if let Some(subject) = &self.info.subject {
            let _ = writeln!(xml, "<dc:subject>{}</dc:subject>", escape_text(subject));
        }
        if let Some(keywords) = &self.info.keywords {
            let _ = writeln!(
                xml,
                "<meta:keyword>{}</meta:keyword>",
                escape_text(keywords)
            );
        }
        let _ = writeln!(
            xml,
            "<dc:language>{}</dc:language>\n<dc:date>{}</dc:date>\n\
             </office:meta>\n</office:document-meta>",
            escape_text(doc_language(&self.info)),
            escape_text(modified_timestamp(&self.info)),
        );
        xml
    }

    fn manifest_xml(&self) -> String {
        let mut xml = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <manifest:manifest xmlns:manifest=\"urn:oasis:names:tc:opendocument:xmlns:manifest:1.0\" \
             manifest:version=\"1.3\">\n\
             <manifest:file-entry manifest:full-path=\"/\" manifest:version=\"1.3\" \
             manifest:media-type=\"application/vnd.oasis.opendocument.text\"/>\n\
             <manifest:file-entry manifest:full-path=\"content.xml\" manifest:media-type=\"text/xml\"/>\n\
             <manifest:file-entry manifest:full-path=\"styles.xml\" manifest:media-type=\"text/xml\"/>\n\
             <manifest:file-entry manifest:full-path=\"meta.xml\" manifest:media-type=\"text/xml\"/>\n",
        );
        for (_, zip_path, media) in self.images.entries() {
            let _ = writeln!(
                xml,
                "<manifest:file-entry manifest:full-path=\"{}\" manifest:media-type=\"{media}\"/>",
                escape_attribute(zip_path),
            );
        }
        xml.push_str("</manifest:manifest>\n");
        xml
    }
}

impl PageWriter for OdtWriter {
    fn set_info(&mut self, info: &DocumentInfo) {
        self.info = info.clone();
    }

    fn page(&mut self, page: &DisplayList, extras: &PageExtras) -> Result<(), OutputError> {
        let extracted = extract_page(page, &self.stext, &self.context)?;
        let bounds = page.bounds();
        let master = self.master_for_size(bounds.width(), bounds.height());
        if let Some(prev) = &self.last_master {
            self.pending_break = true;
            if *prev != master {
                self.pending_master = Some(master.clone());
            }
        }
        self.last_master = Some(master);
        self.page_count += 1;
        let p_style = self.para_style("Text_20_body", false);
        let _ = writeln!(
            self.body,
            "<text:p text:style-name=\"{p_style}\"><text:bookmark text:name=\"page_{}\"/></text:p>",
            self.page_count
        );
        self.write_blocks(&extracted, extracted.blocks(), &extras.links, false)?;
        if self.body.len() > self.context.limits.max_decoded_stream {
            return Err(OutputError::LimitExceeded("ODT content in memory"));
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), OutputError> {
        let content = self.content_xml();
        let styles = self.styles_xml();
        let meta = self.meta_xml();
        let manifest = self.manifest_xml();
        self.zip
            .add("content.xml", content.as_bytes(), ZipMethod::Deflate)?;
        self.zip
            .add("styles.xml", styles.as_bytes(), ZipMethod::Deflate)?;
        self.zip
            .add("meta.xml", meta.as_bytes(), ZipMethod::Deflate)?;
        self.zip.add(
            "META-INF/manifest.xml",
            manifest.as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip.finish()?;
        Ok(())
    }
}

/// Escapes text for ODF, preserving tabs and runs of multiple spaces with `<text:tab/>` and `<text:s/>`.
fn odf_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut spaces = 0_usize;
    let flush_spaces = |out: &mut String, count: &mut usize| {
        if *count == 1 {
            out.push(' ');
        } else if *count > 1 {
            out.push(' ');
            let _ = write!(out, "<text:s text:c=\"{}\"/>", *count - 1);
        }
        *count = 0;
    };
    for ch in text.chars() {
        if ch == ' ' {
            spaces += 1;
        } else if ch == '\t' {
            flush_spaces(&mut out, &mut spaces);
            out.push_str("<text:tab/>");
        } else {
            flush_spaces(&mut out, &mut spaces);
            let mut buf = [0; 4];
            out.push_str(&escape_text(ch.encode_utf8(&mut buf)));
        }
    }
    flush_spaces(&mut out, &mut spaces);
    out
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

    fn make_page() -> (DisplayList, PageExtras) {
        let font = proportional(
            "OdtFont",
            1000.0,
            " ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789.-•\u{05D0}\u{05D1}",
        );
        let mut b = DisplayList::builder(Rect::new(0.0, 0.0, 400.0, 400.0));
        for &(content, x, y, size, bidi) in &[
            ("Heading", 20.0, 40.0, 22.0, 0),
            ("1. Item one", 20.0, 80.0, 12.0, 0),
            ("\u{05D0}\u{05D1}", 20.0, 110.0, 12.0, 1),
        ] {
            let mut sp = TextSpan::new(
                TextFont::Font(font.clone()),
                Matrix::scale(size, -size),
                WritingMode::Horizontal,
            );
            sp.bidi_level = bidi;
            let mut cursor = x;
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
                cursor += adv * size;
            }
            b.push(Event::FillText {
                text: Arc::new(Text { spans: vec![sp] }),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }
        b.push(Event::FillImage {
            image: two_pixels(false, None),
            transform: Matrix::new(30.0, 0.0, 0.0, 15.0, 20.0, 140.0),
            alpha: 1.0,
            params: Default::default(),
        });
        let style = Arc::new(StrokeStyle {
            width: 1.0,
            ..StrokeStyle::default()
        });
        for &y in &[200.0, 230.0, 260.0] {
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
        for &(x, y0, y1) in &[
            (20.0, 200.0, 260.0),
            (120.0, 230.0, 260.0),
            (220.0, 200.0, 260.0),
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
        for &(content, x, y) in &[
            ("Top", 40.0, 220.0),
            ("A", 30.0, 250.0),
            ("B", 130.0, 250.0),
        ] {
            let mut sp = TextSpan::new(
                TextFont::Font(font.clone()),
                Matrix::scale(12.0, -12.0),
                WritingMode::Horizontal,
            );
            for (i, ch) in content.chars().enumerate() {
                let mut buf = [0; 4];
                sp.push(
                    font.glyph_for_char(ch),
                    Point::new(x + i as f32 * 7.2, y),
                    0.6,
                    u32::from(ch),
                    ch.encode_utf8(&mut buf),
                );
            }
            b.push(Event::FillText {
                text: Arc::new(Text { spans: vec![sp] }),
                transform: Matrix::IDENTITY,
                paint: Paint::gray(0.0),
            });
        }
        let extras = PageExtras {
            links: vec![Link {
                areas: vec![Quad::from_rect(Rect::new(15.0, 20.0, 200.0, 50.0))],
                target: LinkTarget::Internal(Destination::page_top(0)),
                description: None,
            }],
        };
        (b.finish(), extras)
    }

    #[test]
    fn odt_starts_with_uncompressed_mimetype_and_valid_xml() {
        let (page, extras) = make_page();
        for mode in ["mode=flow", "mode=frames"] {
            let (sink, buffer) = Sink::memory();
            let options = WriterOptions::parse(mode).expect("valid");
            let mut writer = create_writer(OutputFormat::Odt, options, sink).expect("writer");
            writer.add_page_with(&page, &extras).expect("page");
            writer.finish().expect("finish");
            let bytes = buffer.take();
            assert_eq!(&bytes[30..38], b"mimetype");
            let zip = archive::open(bytes.into()).expect("ZIP");
            assert_eq!(zip.names().first().map(String::as_str), Some("mimetype"));
            assert_eq!(zip.read("mimetype", 128).expect("mime"), ODT_MIME);
            for name in zip.names() {
                if name.ends_with(".xml") {
                    let xml = zip.read(&name, 4 << 20).expect("entry");
                    assert!(Document::parse(&xml).is_ok(), "{mode}: invalid XML {name}");
                }
            }
            let content = String::from_utf8(zip.read("content.xml", 4 << 20).expect("content"))
                .expect("UTF-8");
            assert!(content.contains("style:writing-mode=\"rl-tb\""), "{mode}");
            assert!(
                !content.contains("fo:text-align=\"end\""),
                "{mode}: natural RTL paragraph must not force fo:text-align end"
            );
            assert!(content.contains("<table:covered-table-cell/>"), "{mode}");
            assert!(content.contains("<text:a "), "{mode}");
            assert!(content.contains("<draw:image "), "{mode}");
            if mode == "mode=frames" {
                assert!(
                    content.contains("<draw:text-box>"),
                    "frames missing text-box"
                );
            } else {
                assert!(content.contains("<text:h "), "flow missing heading");
                assert!(content.contains("<text:list "), "flow missing list");
            }
        }
    }
}
