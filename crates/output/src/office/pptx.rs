//! Microsoft `PowerPoint` (`.pptx`, ECMA-376 `PresentationML`) writer with one slide per page.
//!
//! Streams each slide directly to the ZIP archive as pages arrive. Supports `mode=editable`
//! (default: editable text boxes, tables, and embedded images) and `mode=image` (each page
//! rasterized as a full-slide image).

use std::fmt::Write as _;
use std::io::Write;

use rupdf_codec::image::{AlphaMode, ImageData, SampleModel, encode};
use rupdf_core::options::Options;
use rupdf_core::xml::{escape_attribute, escape_text};
use rupdf_core::{ColorRgba8, Matrix, Rect};
use rupdf_display::{DisplayList, Link};
use rupdf_render::{AlphaChannel, Background, RenderOptions, Renderer};
use rupdf_stext::{Block, BlockContent, StextOptions, Style, Table, TextBlock, TextPage};

use super::common::{
    ImageStore, ResolvedLink, Run, StoredImage, build_runs, doc_language, doc_title, extract_page,
    hex_6, image_bounds, is_rtl_chars, modified_timestamp, pt_to_centi_pt, pt_to_emu,
    running_chars, take_semantic_stext,
};
use crate::error::invalid;
use crate::pages::{Context, DocumentInfo, PageExtras, PageWriter};
use crate::params::take_choice;
use crate::picture::Picture;
use crate::{OutputError, Sink, ZipMethod, ZipWriter};

const P_NS: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const A_NS: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const R_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlideMode {
    Editable,
    Image,
}

struct SlideRel {
    id: String,
    rel_type: &'static str,
    target: String,
    external: bool,
}

struct PptxWriter {
    mode: SlideMode,
    resolution: f32,
    stext: StextOptions,
    context: Context,
    info: DocumentInfo,
    zip: ZipWriter<Box<dyn Write + Send>>,
    images: ImageStore,
    slide_size_emu: Option<(i64, i64)>,
    slide_count: usize,
}

pub(super) fn writer(
    options: &mut Options,
    context: Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    let modes = [
        ("editable", SlideMode::Editable),
        ("image", SlideMode::Image),
    ];
    let mode =
        take_choice(options, "mode", &modes, "editable or image")?.unwrap_or(SlideMode::Editable);
    let resolution = match options.take_number("resolution")? {
        Some(value) if !(1.0..=100_000.0).contains(&value) => {
            return Err(invalid(
                "resolution",
                value.to_string(),
                "a number of pixels per inch from 1 to 100000",
            ));
        }
        Some(value) => value as f32,
        None => 150.0,
    };
    let stext = take_semantic_stext(options, false)?;
    Ok(Box::new(PptxWriter {
        mode,
        resolution,
        stext,
        context,
        info: DocumentInfo::default(),
        zip: ZipWriter::new(sink.into_single()?),
        images: ImageStore::new("ppt/media"),
        slide_size_emu: None,
        slide_count: 0,
    }))
}

impl PptxWriter {
    fn render_page_picture(&self, page: &DisplayList) -> Result<Picture, OutputError> {
        let scale = self.resolution / 72.0;
        let mut opts: RenderOptions = self.context.render_options();
        opts.transform = Matrix::scale(scale, scale);
        opts.resolution = (self.resolution, self.resolution);
        opts.alpha = AlphaChannel::None;
        opts.background = Background::Paper;
        let pixmap = Renderer::new(opts).render(page)?;
        let area = pixmap.area();
        let mut data = Vec::with_capacity(pixmap.stride().saturating_mul(pixmap.height() as usize));
        for y in area.y0..area.y1 {
            data.extend_from_slice(pixmap.row_8(y).unwrap_or_default());
        }
        let image = ImageData {
            width: pixmap.width(),
            height: pixmap.height(),
            bits_per_component: 8,
            model: SampleModel::Rgb,
            alpha: AlphaMode::None,
            stride: pixmap.width() as usize * 3,
            data,
            icc: None,
            dpi: Some((self.resolution, self.resolution)),
            orientation: 1,
        };
        Ok(Picture {
            data: encode::png(&image)?.into(),
            extension: "png",
        })
    }

    fn write_editable_slide(
        &mut self,
        page: &DisplayList,
        extras: &PageExtras,
        bounds: Rect,
    ) -> Result<(String, Vec<SlideRel>), OutputError> {
        let extracted = extract_page(page, &self.stext, &self.context)?;
        let mut rels = vec![SlideRel {
            id: "rId1".to_owned(),
            rel_type: "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout",
            target: "../slideLayouts/slideLayout1.xml".to_owned(),
            external: false,
        }];
        let mut sp_tree = String::from(
            "<p:nvGrpSpPr>\
               <p:cNvPr id=\"1\" name=\"\"/>\
               <p:cNvGrpSpPr/><p:nvPr/>\
             </p:nvGrpSpPr>\
             <p:grpSpPr/>\n",
        );
        let mut next_shape_id = 2_usize;
        self.write_slide_blocks(
            &extracted,
            extracted.blocks(),
            &extras.links,
            bounds,
            &mut sp_tree,
            &mut rels,
            &mut next_shape_id,
        )?;
        Ok((wrap_slide_xml(&sp_tree), rels))
    }

    #[expect(clippy::too_many_arguments, reason = "slide XML builder state")]
    fn write_slide_blocks(
        &mut self,
        page: &TextPage,
        blocks: &[Block],
        links: &[Link],
        bounds: Rect,
        out: &mut String,
        rels: &mut Vec<SlideRel>,
        next_shape_id: &mut usize,
    ) -> Result<(), OutputError> {
        let lang = doc_language(&self.info).to_owned();
        for block in blocks {
            match &block.content {
                BlockContent::Text(text) => {
                    write_text_box(
                        page,
                        text,
                        block.bbox,
                        bounds,
                        links,
                        self.context.page_map(),
                        &lang,
                        out,
                        rels,
                        next_shape_id,
                    );
                }
                BlockContent::Image(image) => {
                    let stored = self.images.add_block(image, &self.context, &mut self.zip)?;
                    let rect = image_bounds(image);
                    let x = pt_to_emu((rect.x0 - bounds.x0).max(0.0));
                    let y = pt_to_emu((rect.y0 - bounds.y0).max(0.0));
                    let cx = pt_to_emu(stored.width_pt).max(1);
                    let cy = pt_to_emu(stored.height_pt).max(1);
                    write_slide_picture(
                        &stored,
                        image.alternate.as_deref().unwrap_or(""),
                        (x, y, cx, cy),
                        out,
                        rels,
                        next_shape_id,
                    );
                }
                BlockContent::Grid(table) => {
                    write_slide_table(
                        page,
                        table,
                        block.bbox,
                        bounds,
                        links,
                        self.context.page_map(),
                        &lang,
                        out,
                        rels,
                        next_shape_id,
                    );
                }
                BlockContent::Structure(structure) => {
                    self.write_slide_blocks(
                        page,
                        &structure.children,
                        links,
                        bounds,
                        out,
                        rels,
                        next_shape_id,
                    )?;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl PageWriter for PptxWriter {
    fn set_info(&mut self, info: &DocumentInfo) {
        self.info = info.clone();
    }

    fn page(&mut self, page: &DisplayList, extras: &PageExtras) -> Result<(), OutputError> {
        let bounds = page.bounds();
        if bounds.is_empty() || bounds.is_infinite() {
            return Err(OutputError::Unsupported("a slide without a size"));
        }
        let cx = pt_to_emu(bounds.width().max(72.0));
        let cy = pt_to_emu(bounds.height().max(72.0));
        self.slide_size_emu.get_or_insert((cx, cy));

        self.slide_count += 1;
        let slide_num = self.slide_count;
        let (slide_xml, rels) = match self.mode {
            SlideMode::Editable => self.write_editable_slide(page, extras, bounds)?,
            SlideMode::Image => {
                let picture = self.render_page_picture(page)?;
                let stored = self.images.add_picture(
                    &picture,
                    bounds.width(),
                    bounds.height(),
                    &mut self.zip,
                )?;
                let mut rels = vec![SlideRel {
                    id: "rId1".to_owned(),
                    rel_type: "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout",
                    target: "../slideLayouts/slideLayout1.xml".to_owned(),
                    external: false,
                }];
                let mut sp_tree = String::from(
                    "<p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>\
                     <p:grpSpPr/>\n",
                );
                let mut next_id = 2;
                let (slide_cx, slide_cy) = self.slide_size_emu.unwrap_or((cx, cy));
                write_slide_picture(
                    &stored,
                    &format!("Page {slide_num}"),
                    (0, 0, slide_cx, slide_cy),
                    &mut sp_tree,
                    &mut rels,
                    &mut next_id,
                );
                (wrap_slide_xml(&sp_tree), rels)
            }
        };

        let slide_path = format!("ppt/slides/slide{slide_num}.xml");
        let rels_path = format!("ppt/slides/_rels/slide{slide_num}.xml.rels");
        self.zip
            .add(&slide_path, slide_xml.as_bytes(), ZipMethod::Deflate)?;
        self.zip.add(
            &rels_path,
            slide_rels_xml(&rels).as_bytes(),
            ZipMethod::Deflate,
        )?;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), OutputError> {
        // Default 16:9 widescreen if no pages were added.
        let (cx, cy) = self.slide_size_emu.unwrap_or((9_144_000, 5_143_500));
        self.zip.add(
            "[Content_Types].xml",
            content_types_xml(self.slide_count, self.images.entries()).as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip
            .add("_rels/.rels", ROOT_RELS.as_bytes(), ZipMethod::Deflate)?;
        self.zip.add(
            "docProps/core.xml",
            core_xml(&self.info).as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip.add(
            "docProps/app.xml",
            app_xml(self.slide_count).as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip.add(
            "ppt/presentation.xml",
            presentation_xml(cx, cy, self.slide_count).as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip.add(
            "ppt/_rels/presentation.xml.rels",
            presentation_rels_xml(self.slide_count).as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip.add(
            "ppt/slideMasters/slideMaster1.xml",
            SLIDE_MASTER_XML.as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip.add(
            "ppt/slideMasters/_rels/slideMaster1.xml.rels",
            SLIDE_MASTER_RELS.as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip.add(
            "ppt/slideLayouts/slideLayout1.xml",
            SLIDE_LAYOUT_XML.as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip.add(
            "ppt/slideLayouts/_rels/slideLayout1.xml.rels",
            SLIDE_LAYOUT_RELS.as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip.add(
            "ppt/theme/theme1.xml",
            THEME_XML.as_bytes(),
            ZipMethod::Deflate,
        )?;
        self.zip.finish()?;
        Ok(())
    }
}

fn wrap_slide_xml(sp_tree: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <p:sld xmlns:p=\"{P_NS}\" xmlns:a=\"{A_NS}\" xmlns:r=\"{R_NS}\">\n\
         <p:cSld><p:spTree>\n{sp_tree}</p:spTree></p:cSld>\n\
         </p:sld>\n"
    )
}

fn add_slide_rel(
    rels: &mut Vec<SlideRel>,
    rel_type: &'static str,
    target: String,
    external: bool,
) -> String {
    if let Some(existing) = rels
        .iter()
        .find(|r| r.rel_type == rel_type && r.target == target && r.external == external)
    {
        return existing.id.clone();
    }
    let id = format!("rId{}", rels.len() + 1);
    rels.push(SlideRel {
        id: id.clone(),
        rel_type,
        target,
        external,
    });
    id
}

#[expect(clippy::too_many_arguments, reason = "PowerPoint shape formatting")]
fn write_text_box(
    page: &TextPage,
    block: &TextBlock,
    bbox: Rect,
    bounds: Rect,
    links: &[Link],
    page_map: Option<&[usize]>,
    lang: &str,
    out: &mut String,
    rels: &mut Vec<SlideRel>,
    next_shape_id: &mut usize,
) {
    let lines = page.block_lines(block);
    if lines.is_empty() {
        return;
    }
    let id = *next_shape_id;
    *next_shape_id += 1;
    let x = pt_to_emu((bbox.x0 - bounds.x0).max(0.0));
    let y = pt_to_emu((bbox.y0 - bounds.y0).max(0.0));
    let cx = pt_to_emu(bbox.width().max(24.0) + 4.0);
    let cy = pt_to_emu(bbox.height().max(12.0) + 2.0);
    let chars = running_chars(page, lines);
    let rtl = is_rtl_chars(&chars);
    let runs = build_runs(page, &chars, links, page_map);

    let _ = write!(
        out,
        "<p:sp>\
           <p:nvSpPr><p:cNvPr id=\"{id}\" name=\"TextBox {id}\"/><p:cNvSpPr txBox=\"1\"/><p:nvPr/></p:nvSpPr>\
           <p:spPr>\
             <a:xfrm><a:off x=\"{x}\" y=\"{y}\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm>\
             <a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom>\
             <a:noFill/>\
           </p:spPr>\
           <p:txBody>\
             <a:bodyPr wrap=\"square\" lIns=\"0\" tIns=\"0\" rIns=\"0\" bIns=\"0\"/>\
             <a:lstStyle/>\
             <a:p>{}",
        if rtl {
            "<a:pPr rtl=\"1\" algn=\"r\"/>"
        } else {
            ""
        },
    );
    write_drawingml_runs(&runs, lang, out, rels);
    out.push_str("</a:p></p:txBody></p:sp>\n");
}

fn write_drawingml_runs(runs: &[Run], lang: &str, out: &mut String, rels: &mut Vec<SlideRel>) {
    let lang_attr = escape_attribute(lang);
    for run in runs {
        let sz = pt_to_centi_pt(run.size_pt);
        let b = u8::from(run.style.contains(Style::BOLD));
        let i = u8::from(run.style.contains(Style::ITALIC));
        let u = if run.style.contains(Style::UNDERLINE) || run.link.is_some() {
            " u=\"sng\""
        } else {
            ""
        };
        let strike = if run.style.contains(Style::STRIKEOUT) {
            " strike=\"sngStrike\""
        } else {
            ""
        };
        let baseline = if run.style.contains(Style::SUPERSCRIPT) {
            " baseline=\"30000\""
        } else if run.style.contains(Style::SUBSCRIPT) {
            " baseline=\"-25000\""
        } else {
            ""
        };
        let color = if run.color != ColorRgba8::BLACK {
            hex_6(run.color)
        } else if run.link.is_some() {
            "0563C1".to_owned()
        } else {
            "000000".to_owned()
        };
        let font = escape_attribute(&run.font);
        let hlink = match &run.link {
            Some(ResolvedLink::External(uri)) => {
                let rid = add_slide_rel(
                    rels,
                    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink",
                    uri.clone(),
                    true,
                );
                format!("<a:hlinkClick r:id=\"{rid}\"/>")
            }
            Some(ResolvedLink::InternalPage(target_slide)) => {
                let rid = add_slide_rel(
                    rels,
                    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide",
                    format!("slide{target_slide}.xml"),
                    false,
                );
                format!("<a:hlinkClick r:id=\"{rid}\" action=\"ppaction://hlinksldjump\"/>")
            }
            None => String::new(),
        };
        let highlight = if run.style.contains(Style::HIGHLIGHT) {
            "<a:highlight><a:srgbClr val=\"FFFF00\"/></a:highlight>"
        } else {
            ""
        };
        let _ = write!(
            out,
            "<a:r><a:rPr lang=\"{lang_attr}\" sz=\"{sz}\" b=\"{b}\" i=\"{i}\"{u}{strike}{baseline}>\
             <a:solidFill><a:srgbClr val=\"{color}\"/></a:solidFill>{highlight}\
             <a:latin typeface=\"{font}\"/><a:ea typeface=\"{font}\"/><a:cs typeface=\"{font}\"/>\
             {hlink}</a:rPr><a:t>{}</a:t></a:r>",
            escape_text(&run.text),
        );
    }
}

fn write_slide_picture(
    stored: &StoredImage,
    descr: &str,
    (x, y, cx, cy): (i64, i64, i64, i64),
    out: &mut String,
    rels: &mut Vec<SlideRel>,
    next_shape_id: &mut usize,
) {
    let id = *next_shape_id;
    *next_shape_id += 1;
    let rid = add_slide_rel(
        rels,
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image",
        format!("../media/{}", stored.filename),
        false,
    );
    let _ = writeln!(
        out,
        "<p:pic>\
           <p:nvPicPr>\
             <p:cNvPr id=\"{id}\" name=\"{}\" descr=\"{}\"/>\
             <p:cNvPicPr><a:picLocks noChangeAspect=\"1\"/></p:cNvPicPr>\
             <p:nvPr/>\
           </p:nvPicPr>\
           <p:blipFill>\
             <a:blip r:embed=\"{rid}\"/>\
             <a:stretch><a:fillRect/></a:stretch>\
           </p:blipFill>\
           <p:spPr>\
             <a:xfrm><a:off x=\"{x}\" y=\"{y}\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm>\
             <a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom>\
           </p:spPr>\
         </p:pic>",
        escape_attribute(&stored.filename),
        escape_attribute(descr),
    );
}

#[expect(clippy::too_many_arguments, reason = "PowerPoint table formatting")]
fn write_slide_table(
    page: &TextPage,
    table: &Table,
    bbox: Rect,
    bounds: Rect,
    links: &[Link],
    page_map: Option<&[usize]>,
    lang: &str,
    out: &mut String,
    rels: &mut Vec<SlideRel>,
    next_shape_id: &mut usize,
) {
    let cols = table.columns();
    let rows = table.rows();
    if cols == 0 || rows == 0 {
        return;
    }
    let id = *next_shape_id;
    *next_shape_id += 1;
    let x = pt_to_emu((bbox.x0 - bounds.x0).max(0.0));
    let y = pt_to_emu((bbox.y0 - bounds.y0).max(0.0));
    let cx = pt_to_emu(bbox.width().max(40.0));
    let cy = pt_to_emu(bbox.height().max(20.0));

    let _ = write!(
        out,
        "<p:graphicFrame>\
           <p:nvGraphicFramePr><p:cNvPr id=\"{id}\" name=\"Table {id}\"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr>\
           <p:xfrm><a:off x=\"{x}\" y=\"{y}\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></p:xfrm>\
           <a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/table\">\
           <a:tbl><a:tblPr firstRow=\"{}\"/><a:tblGrid>",
        u8::from(table.header_rows > 0),
    );
    for w in table.column_edges.windows(2) {
        let _ = write!(
            out,
            "<a:gridCol w=\"{}\"/>",
            pt_to_emu((w[1] - w[0]).max(20.0))
        );
    }
    out.push_str("</a:tblGrid>\n");

    #[derive(Clone, Copy)]
    enum Slot {
        Origin(usize),
        HMerge,
        VMerge,
        BothMerge,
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
        for (r, row_slots) in grid.iter_mut().enumerate().take(r_end).skip(r0) {
            for (c, slot) in row_slots.iter_mut().enumerate().take(c_end).skip(c0) {
                *slot = match (r == r0, c == c0) {
                    (true, true) => Slot::Origin(idx),
                    (true, false) => Slot::HMerge,
                    (false, true) => Slot::VMerge,
                    (false, false) => Slot::BothMerge,
                };
            }
        }
    }

    for (r, row_slots) in grid.iter().enumerate() {
        let row_h = table
            .row_edges
            .get(r..=r + 1)
            .map_or(20.0, |e| (e[1] - e[0]).max(12.0));
        let _ = write!(out, "<a:tr h=\"{}\">", pt_to_emu(row_h));
        for &slot in row_slots {
            match slot {
                Slot::Empty => {
                    out.push_str(
                        "<a:tc><a:txBody><a:bodyPr/><a:lstStyle/><a:p/></a:txBody><a:tcPr/></a:tc>",
                    );
                }
                Slot::HMerge => {
                    out.push_str("<a:tc hMerge=\"1\"><a:txBody><a:bodyPr/><a:lstStyle/><a:p/></a:txBody><a:tcPr/></a:tc>");
                }
                Slot::VMerge => {
                    out.push_str("<a:tc vMerge=\"1\"><a:txBody><a:bodyPr/><a:lstStyle/><a:p/></a:txBody><a:tcPr/></a:tc>");
                }
                Slot::BothMerge => {
                    out.push_str("<a:tc hMerge=\"1\" vMerge=\"1\"><a:txBody><a:bodyPr/><a:lstStyle/><a:p/></a:txBody><a:tcPr/></a:tc>");
                }
                Slot::Origin(idx) => {
                    let cell = &table.cells[idx];
                    out.push_str("<a:tc");
                    if cell.column_span > 1 {
                        let _ = write!(out, " gridSpan=\"{}\"", cell.column_span);
                    }
                    if cell.row_span > 1 {
                        let _ = write!(out, " rowSpan=\"{}\"", cell.row_span);
                    }
                    out.push_str("><a:txBody><a:bodyPr/><a:lstStyle/>");
                    let mut wrote = false;
                    for block in &cell.blocks {
                        if let BlockContent::Text(tb) = &block.content {
                            let chars = running_chars(page, page.block_lines(tb));
                            let runs = build_runs(page, &chars, links, page_map);
                            out.push_str("<a:p>");
                            write_drawingml_runs(&runs, lang, out, rels);
                            out.push_str("</a:p>");
                            wrote = true;
                        }
                    }
                    if !wrote {
                        out.push_str("<a:p/>");
                    }
                    out.push_str("</a:txBody><a:tcPr/></a:tc>");
                }
            }
        }
        out.push_str("</a:tr>\n");
    }
    out.push_str("</a:tbl></a:graphicData></a:graphic></p:graphicFrame>\n");
}

fn slide_rels_xml(rels: &[SlideRel]) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n",
    );
    for rel in rels {
        let mode = if rel.external {
            " TargetMode=\"External\""
        } else {
            ""
        };
        let _ = writeln!(
            xml,
            "<Relationship Id=\"{}\" Type=\"{}\" Target=\"{}\"{mode}/>",
            rel.id,
            rel.rel_type,
            escape_attribute(&rel.target),
        );
    }
    xml.push_str("</Relationships>\n");
    xml
}

fn content_types_xml(slide_count: usize, images: &[(String, String, &'static str)]) -> String {
    let mut has_png = false;
    let mut has_jpg = false;
    for (_, _, media) in images {
        has_png |= *media == "image/png";
        has_jpg |= *media == "image/jpeg";
    }
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\n\
         <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\n\
         <Default Extension=\"xml\" ContentType=\"application/xml\"/>\n",
    );
    if has_png {
        xml.push_str("<Default Extension=\"png\" ContentType=\"image/png\"/>\n");
    }
    if has_jpg {
        xml.push_str("<Default Extension=\"jpg\" ContentType=\"image/jpeg\"/>\n");
    }
    xml.push_str(
        "<Override PartName=\"/ppt/presentation.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml\"/>\n\
         <Override PartName=\"/ppt/slideMasters/slideMaster1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml\"/>\n\
         <Override PartName=\"/ppt/slideLayouts/slideLayout1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml\"/>\n\
         <Override PartName=\"/ppt/theme/theme1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.theme+xml\"/>\n\
         <Override PartName=\"/docProps/core.xml\" ContentType=\"application/vnd.openxmlformats-package.core-properties+xml\"/>\n\
         <Override PartName=\"/docProps/app.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.extended-properties+xml\"/>\n",
    );
    for idx in 1..=slide_count {
        let _ = writeln!(
            xml,
            "<Override PartName=\"/ppt/slides/slide{idx}.xml\" \
             ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.slide+xml\"/>"
        );
    }
    xml.push_str("</Types>\n");
    xml
}

fn presentation_xml(cx: i64, cy: i64, slide_count: usize) -> String {
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <p:presentation xmlns:p=\"{P_NS}\" xmlns:a=\"{A_NS}\" xmlns:r=\"{R_NS}\">\n\
         <p:sldMasterIdLst><p:sldMasterId id=\"2147483648\" r:id=\"rId1\"/></p:sldMasterIdLst>\n\
         <p:sldIdLst>\n"
    );
    for idx in 1..=slide_count {
        let _ = writeln!(
            xml,
            "<p:sldId id=\"{}\" r:id=\"rId{}\"/>",
            255 + idx,
            idx + 1,
        );
    }
    let _ = writeln!(
        xml,
        "</p:sldIdLst>\n\
         <p:sldSz cx=\"{cx}\" cy=\"{cy}\"/>\n\
         <p:notesSz cx=\"6858000\" cy=\"9144000\"/>\n\
         </p:presentation>"
    );
    xml
}

fn presentation_rels_xml(slide_count: usize) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n\
         <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster\" Target=\"slideMasters/slideMaster1.xml\"/>\n",
    );
    for idx in 1..=slide_count {
        let _ = writeln!(
            xml,
            "<Relationship Id=\"rId{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide\" Target=\"slides/slide{idx}.xml\"/>",
            idx + 1,
        );
    }
    xml.push_str("</Relationships>\n");
    xml
}

const ROOT_RELS: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"ppt/presentation.xml\"/>\n\
<Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/metadata/core-properties\" Target=\"docProps/core.xml\"/>\n\
<Relationship Id=\"rId3\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties\" Target=\"docProps/app.xml\"/>\n\
</Relationships>\n";

const SLIDE_MASTER_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<p:sldMaster xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\" \
xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\n\
<p:cSld><p:bg><p:bgPr><a:solidFill><a:srgbClr val=\"FFFFFF\"/></a:solidFill><a:effectLst/></p:bgPr></p:bg>\
<p:spTree><p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/></p:spTree></p:cSld>\n\
<p:clrMap bg1=\"lt1\" tx1=\"dk1\" bg2=\"lt2\" tx2=\"dk2\" accent1=\"accent1\" accent2=\"accent2\" \
accent3=\"accent3\" accent4=\"accent4\" accent5=\"accent5\" accent6=\"accent6\" hlink=\"hlink\" folHlink=\"folHlink\"/>\n\
<p:sldLayoutIdLst><p:sldLayoutId id=\"2147483649\" r:id=\"rId1\"/></p:sldLayoutIdLst>\n\
</p:sldMaster>\n";

const SLIDE_MASTER_RELS: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout\" Target=\"../slideLayouts/slideLayout1.xml\"/>\n\
<Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme\" Target=\"../theme/theme1.xml\"/>\n\
</Relationships>\n";

const SLIDE_LAYOUT_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<p:sldLayout xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\" \
xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" type=\"blank\">\n\
<p:cSld name=\"Blank\"><p:spTree><p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/></p:spTree></p:cSld>\n\
</p:sldLayout>\n";

const SLIDE_LAYOUT_RELS: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster\" Target=\"../slideMasters/slideMaster1.xml\"/>\n\
</Relationships>\n";

const THEME_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<a:theme xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" name=\"RuPDF\">\n\
<a:themeElements>\
  <a:clrScheme name=\"RuPDF\">\
    <a:dk1><a:srgbClr val=\"000000\"/></a:dk1><a:lt1><a:srgbClr val=\"FFFFFF\"/></a:lt1>\
    <a:dk2><a:srgbClr val=\"44546A\"/></a:dk2><a:lt2><a:srgbClr val=\"E7E6E6\"/></a:lt2>\
    <a:accent1><a:srgbClr val=\"4472C4\"/></a:accent1><a:accent2><a:srgbClr val=\"ED7D31\"/></a:accent2>\
    <a:accent3><a:srgbClr val=\"A5A5A5\"/></a:accent3><a:accent4><a:srgbClr val=\"FFC000\"/></a:accent4>\
    <a:accent5><a:srgbClr val=\"5B9BD5\"/></a:accent5><a:accent6><a:srgbClr val=\"70AD47\"/></a:accent6>\
    <a:hlink><a:srgbClr val=\"0563C1\"/></a:hlink><a:folHlink><a:srgbClr val=\"954F72\"/></a:folHlink>\
  </a:clrScheme>\
  <a:fontScheme name=\"RuPDF\">\
    <a:majorFont><a:latin typeface=\"Calibri\"/><a:ea typeface=\"\"/><a:cs typeface=\"\"/></a:majorFont>\
    <a:minorFont><a:latin typeface=\"Calibri\"/><a:ea typeface=\"\"/><a:cs typeface=\"\"/></a:minorFont>\
  </a:fontScheme>\
  <a:fmtScheme name=\"RuPDF\">\
    <a:fillStyleLst>\
      <a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill>\
      <a:solidFill><a:schemeClr val=\"phClr\"><a:tint val=\"65000\"/></a:schemeClr></a:solidFill>\
      <a:solidFill><a:schemeClr val=\"phClr\"><a:shade val=\"85000\"/></a:schemeClr></a:solidFill>\
    </a:fillStyleLst>\
    <a:lnStyleLst>\
      <a:ln w=\"6350\" cap=\"flat\" cmpd=\"sng\" algn=\"ctr\"><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:prstDash val=\"solid\"/><a:miter lim=\"800000\"/></a:ln>\
      <a:ln w=\"12700\" cap=\"flat\" cmpd=\"sng\" algn=\"ctr\"><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:prstDash val=\"solid\"/><a:miter lim=\"800000\"/></a:ln>\
      <a:ln w=\"19050\" cap=\"flat\" cmpd=\"sng\" algn=\"ctr\"><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:prstDash val=\"solid\"/><a:miter lim=\"800000\"/></a:ln>\
    </a:lnStyleLst>\
    <a:effectStyleLst>\
      <a:effectStyle><a:effectLst/></a:effectStyle>\
      <a:effectStyle><a:effectLst/></a:effectStyle>\
      <a:effectStyle><a:effectLst/></a:effectStyle>\
    </a:effectStyleLst>\
    <a:bgFillStyleLst>\
      <a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill>\
      <a:solidFill><a:schemeClr val=\"phClr\"><a:tint val=\"95000\"/></a:schemeClr></a:solidFill>\
      <a:solidFill><a:schemeClr val=\"phClr\"><a:shade val=\"85000\"/></a:schemeClr></a:solidFill>\
    </a:bgFillStyleLst>\
  </a:fmtScheme>\
</a:themeElements>\n\
</a:theme>\n";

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

fn app_xml(slides: usize) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <Properties xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/extended-properties\">\n\
         <Application>RuPDF</Application>\n\
         <Slides>{slides}</Slides>\n\
         </Properties>\n"
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_core::archive;
    use rupdf_core::xml::Document;
    use rupdf_core::{Matrix, Point, Rect};
    use rupdf_display::{DisplayList, Event, Paint, Text, TextFont, TextSpan};
    use rupdf_font::WritingMode;

    use super::*;
    use crate::picture::tests::two_pixels;
    use crate::webfont::tests::proportional;
    use crate::{OutputFormat, WriterOptions, create_writer};

    fn slide_page(label: &str) -> DisplayList {
        let font = proportional(
            "SlideFont",
            1000.0,
            " ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
        );
        let mut b = DisplayList::builder(Rect::new(0.0, 0.0, 720.0, 405.0));
        let mut sp = TextSpan::new(
            TextFont::Font(font.clone()),
            Matrix::scale(24.0, -24.0),
            WritingMode::Horizontal,
        );
        let mut cursor = 40.0;
        for ch in label.chars() {
            let mut buf = [0; 4];
            let id = font.glyph_for_char(ch);
            let adv = id.map_or(0.6, |g| font.advance(g, WritingMode::Horizontal));
            sp.push(
                id,
                Point::new(cursor, 80.0),
                adv,
                u32::from(ch),
                ch.encode_utf8(&mut buf),
            );
            cursor += adv * 24.0;
        }
        b.push(Event::FillText {
            text: Arc::new(Text { spans: vec![sp] }),
            transform: Matrix::IDENTITY,
            paint: Paint::rgb(0.0, 0.2, 0.6),
        });
        b.push(Event::FillImage {
            image: two_pixels(false, None),
            transform: Matrix::new(60.0, 0.0, 0.0, 30.0, 40.0, 120.0),
            alpha: 1.0,
            params: Default::default(),
        });
        b.finish()
    }

    #[test]
    fn pptx_writes_one_slide_per_page_in_both_modes() {
        let p1 = slide_page("Slide One");
        let p2 = slide_page("Slide Two");
        for options in ["mode=editable", "mode=image,resolution=36"] {
            let (sink, buffer) = Sink::memory();
            let opts = WriterOptions::parse(options).expect("valid");
            let mut writer = create_writer(OutputFormat::Pptx, opts, sink).expect("writer");
            writer.add_page(&p1).expect("p1");
            writer.add_page(&p2).expect("p2");
            writer.finish().expect("finish");
            let zip = archive::open(buffer.take().into()).expect("ZIP");
            for name in zip.names() {
                if name.ends_with(".xml") || name.ends_with(".rels") {
                    let xml = zip.read(&name, 4 << 20).expect("xml");
                    assert!(
                        Document::parse(&xml).is_ok(),
                        "{options}: invalid XML {name}"
                    );
                }
            }
            assert!(zip.contains("ppt/slides/slide1.xml"));
            assert!(zip.contains("ppt/slides/slide2.xml"));
            let s1 = String::from_utf8(zip.read("ppt/slides/slide1.xml", 4 << 20).expect("s1"))
                .expect("UTF-8");
            if options.contains("editable") {
                assert!(s1.contains("Slide One"), "{s1}");
                assert!(s1.contains("<a:ea typeface=\"SlideFont\"/>"), "{s1}");
                assert!(s1.contains("<p:pic>"), "{s1}");
            } else {
                assert!(s1.contains("<p:pic>"), "{s1}");
            }
        }
    }

    #[test]
    fn pptx_theme_style_lists_have_at_least_three_entries() {
        let page = slide_page("Theme Check");
        let (sink, buffer) = Sink::memory();
        let mut writer =
            create_writer(OutputFormat::Pptx, WriterOptions::default(), sink).expect("writer");
        writer.add_page(&page).expect("page");
        writer.finish().expect("finish");

        let zip = archive::open(buffer.take().into()).expect("ZIP");
        let theme_bytes = zip
            .read("ppt/theme/theme1.xml", 1 << 20)
            .expect("theme1.xml");
        assert!(
            Document::parse(&theme_bytes).is_ok(),
            "theme1.xml must be valid XML"
        );
        let theme = String::from_utf8(theme_bytes).expect("UTF-8");

        for (list_tag, item_prefix) in [
            ("a:fillStyleLst", "<a:solidFill>"),
            ("a:lnStyleLst", "<a:ln "),
            ("a:effectStyleLst", "<a:effectStyle>"),
            ("a:bgFillStyleLst", "<a:solidFill>"),
        ] {
            let open = format!("<{list_tag}>");
            let close = format!("</{list_tag}>");
            let (_, after_open) = theme
                .split_once(&open)
                .unwrap_or_else(|| panic!("missing {open} in theme1.xml"));
            let (inner, _) = after_open
                .split_once(&close)
                .unwrap_or_else(|| panic!("missing {close} in theme1.xml"));
            let entry_count = inner.matches(item_prefix).count();
            assert!(
                entry_count >= 3,
                "ECMA-376 requires >= 3 entries in {list_tag}, got {entry_count}: {inner}"
            );
        }
    }
}
