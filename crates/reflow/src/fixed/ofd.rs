//! Pure-Rust Open Fixed-layout Document (`OFD`, `GB/T 33190`) reader.
//!
//! Opens `ZIP`-based `OFD` packages through [`ZipArchive`], parses `OFD.xml`, `Document.xml`,
//! `PublicRes.xml`, `DocumentRes.xml`, optional template pages, and each page's `Content.xml`,
//! converts millimeter coordinates to 72-DPI points (`mm * 72.0 / 25.4`), and implements
//! [`PagedDocument`] via [`OfdDocument`].

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use rupdf_core::archive::{Archive, ZipArchive};
use rupdf_core::xml::{Document, Node};
use rupdf_core::{CancelToken, Diagnostics, DocumentFormat, Matrix, Path, Point, Rect};
use rupdf_display::{
    Destination, DisplayList, Event, FillRule, GlyphDrawing, GlyphProgram, Interpolation, LineCap,
    LineJoin, Link, LinkTarget, MetadataKey, OutlineItem, PageError, PageOptions, PagedDocument,
    Paint, StrokeStyle, Text, TextFont, TextSpan,
};
use rupdf_font::{FallbackQuery, Font, FontLibrary, GlyphId, WritingMode};

use super::geometry::{self, Scanner};
use super::picture::Picture;
use super::uri;
use crate::{OpenOptions, ReflowError};

/// Conversion factor from `OFD` millimeters to 72-DPI PDF points.
const MM_TO_PT: f32 = 72.0 / 25.4;
/// Default A4 page size in points (`210 mm x 297 mm`).
const DEFAULT_PAGE_SIZE: (f32, f32) = (210.0 * MM_TO_PT, 297.0 * MM_TO_PT);
/// Maximum pages accepted in one `OFD` document.
const MAX_PAGES: usize = 200_000;
/// Maximum `PageBlock` nesting depth.
const MAX_BLOCK_DEPTH: usize = 32;
/// Maximum `OutlineElem` nesting depth.
const MAX_OUTLINE_DEPTH: usize = 32;
/// Maximum repeat count for `OFD` `DeltaX`/`DeltaY` `g count delta` shorthand.
const MAX_DELTA_REPEAT: usize = 65_536;

/// Opens an `OFD` (`GB/T 33190`) document as a boxed [`PagedDocument`].
///
/// # Errors
///
/// Fails if the input is not a valid `ZIP` archive, lacks `OFD.xml` or `Document.xml`, or
/// contains no readable pages.
pub fn open(
    bytes: Arc<[u8]>,
    options: &OpenOptions,
) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    Ok(Arc::new(OfdDocument::open(bytes, options)?))
}

/// A parsed `OFD` (`GB/T 33190`) fixed-layout document implementing [`PagedDocument`].
#[derive(Debug)]
pub struct OfdDocument {
    archive: Arc<ZipArchive>,
    fonts: Arc<FontLibrary>,
    diagnostics: Diagnostics,
    limit: usize,
    default_page_box: Rect,
    pages: Vec<OfdPage>,
    page_ids: HashMap<String, usize>,
    templates: HashMap<String, String>,
    res_fonts: HashMap<String, OfdFontDef>,
    res_media: HashMap<String, String>,
    res_colorspaces: HashMap<String, OfdColorSpaceKind>,
    metadata: Vec<(MetadataKey, String)>,
    outline: Vec<OutlineItem>,
}

#[derive(Debug)]
struct OfdPage {
    content_path: String,
    size: OnceLock<(f32, f32)>,
}

#[derive(Debug, Clone)]
struct OfdFontDef {
    name: String,
    family: String,
    bold: bool,
    italic: bool,
    file_path: Option<String>,
    loaded: OnceLock<Option<Font>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OfdColorSpaceKind {
    Rgb,
    Cmyk,
    Gray,
}

/// Minimal fallback [`GlyphProgram`] used when neither an embedded `OFD` font nor `FontLibrary`
/// provides a matching font face.
#[derive(Debug)]
struct OfdFallbackGlyphs {
    name: String,
}

impl GlyphProgram for OfdFallbackGlyphs {
    fn name(&self) -> &str {
        &self.name
    }

    fn glyph_bounds(&self, _glyph: GlyphId) -> Rect {
        Rect::new(0.0, -0.2, 0.55, 0.8)
    }

    fn glyph(&self, _glyph: GlyphId) -> Option<GlyphDrawing> {
        None
    }
}

impl OfdDocument {
    /// Opens and indexes an `OFD` document from raw `ZIP` container bytes.
    ///
    /// # Errors
    ///
    /// - Returns [`ReflowError::Archive`] if `bytes` is not a valid `ZIP` container.
    /// - Returns [`ReflowError::Corrupt`] if `OFD.xml`, `Document.xml`, or any page list is
    ///   missing or unreadable.
    pub fn open(bytes: Arc<[u8]>, options: &OpenOptions) -> Result<Self, ReflowError> {
        let archive = Arc::new(ZipArchive::new(bytes)?);
        let limit = options.limits.max_decoded_stream;
        let diagnostics = options.diagnostics.clone();

        let ofd_xml = read_xml(&archive, "OFD.xml", limit, &diagnostics)
            .ok_or(ReflowError::Corrupt("OFD package missing OFD.xml"))?;
        let ofd_root = ofd_xml
            .root()
            .ok_or(ReflowError::Corrupt("OFD.xml has no root element"))?;
        let doc_body = ofd_root
            .find("DocBody")
            .ok_or(ReflowError::Corrupt("OFD.xml missing DocBody"))?;

        let mut metadata = parse_doc_info(doc_body);
        metadata.push((MetadataKey::Format, "OFD".to_owned()));

        let doc_root_rel = doc_body
            .find("DocRoot")
            .map(|n| n.text().trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Doc_0/Document.xml".to_owned());
        let doc_root_path = uri::resolve("OFD.xml", &doc_root_rel)
            .ok_or(ReflowError::Corrupt("invalid OFD DocRoot path"))?;

        let doc_xml = read_xml(&archive, &doc_root_path, limit, &diagnostics)
            .ok_or(ReflowError::Corrupt("OFD missing Document.xml"))?;
        let doc_root = doc_xml
            .root()
            .ok_or(ReflowError::Corrupt("Document.xml has no root element"))?;

        let mut default_page_box = Rect::new(0.0, 0.0, 210.0, 297.0);
        let mut res_fonts = HashMap::new();
        let mut res_media = HashMap::new();
        let mut res_colorspaces = HashMap::new();
        let mut templates = HashMap::new();

        if let Some(common) = doc_root.find("CommonData") {
            if let Some(area) = common.find("PageArea")
                && let Some(pb) = area
                    .find("PhysicalBox")
                    .or_else(|| area.find("ApplicationBox"))
                && let Some(rect) = parse_box_mm(&pb.text())
            {
                default_page_box = rect;
            }
            for res_tag in ["PublicRes", "DocumentRes"] {
                for res_node in common.elements().filter(|n| n.local_name() == res_tag) {
                    let rel = res_node.text();
                    if let Some(res_path) = uri::resolve(&doc_root_path, rel.trim()) {
                        load_resource_file(
                            &archive,
                            &res_path,
                            limit,
                            &diagnostics,
                            &mut res_fonts,
                            &mut res_media,
                            &mut res_colorspaces,
                        );
                    }
                }
            }
            for tpl in common
                .elements()
                .filter(|n| n.local_name() == "TemplatePage")
            {
                if let (Some(id), Some(base_loc)) = (tpl.attr("ID"), tpl.attr("BaseLoc"))
                    && let Some(resolved) = uri::resolve(&doc_root_path, base_loc)
                {
                    templates.insert(id.to_owned(), resolved);
                }
            }
        }

        let mut pages = Vec::new();
        let mut page_ids = HashMap::new();
        if let Some(pages_node) = doc_root.find("Pages") {
            for page_node in pages_node
                .elements()
                .filter(|n| n.local_name() == "Page")
                .take(MAX_PAGES)
            {
                let Some(base_loc) = page_node.attr("BaseLoc") else {
                    continue;
                };
                let Some(content_path) = uri::resolve(&doc_root_path, base_loc) else {
                    continue;
                };
                let index = pages.len();
                if let Some(id) = page_node.attr("ID") {
                    page_ids.insert(id.to_owned(), index);
                }
                pages.push(OfdPage {
                    content_path,
                    size: OnceLock::new(),
                });
            }
        }
        if pages.is_empty() {
            return Err(ReflowError::Corrupt("OFD document contains no pages"));
        }

        let outline = doc_root
            .find("Outlines")
            .map(|node| parse_outlines(node, &page_ids, 0))
            .unwrap_or_default();

        Ok(Self {
            archive,
            fonts: Arc::clone(&options.fonts),
            diagnostics,
            limit,
            default_page_box,
            pages,
            page_ids,
            templates,
            res_fonts,
            res_media,
            res_colorspaces,
            metadata,
            outline,
        })
    }

    fn resolve_page_size(&self, page: &OfdPage, doc: Option<&Document>) -> (f32, f32) {
        *page.size.get_or_init(|| {
            let mm_box = doc
                .and_then(Document::root)
                .and_then(|r| r.child("Area"))
                .and_then(|a| a.find("PhysicalBox").or_else(|| a.find("ApplicationBox")))
                .and_then(|n| parse_box_mm(&n.text()))
                .unwrap_or(self.default_page_box);
            let w = (mm_box.width() * MM_TO_PT).max(1.0);
            let h = (mm_box.height() * MM_TO_PT).max(1.0);
            if w.is_finite() && h.is_finite() {
                (w, h)
            } else {
                DEFAULT_PAGE_SIZE
            }
        })
    }

    fn resolve_font(&self, font_id: &str) -> TextFont {
        if let Some(def) = self.res_fonts.get(font_id) {
            let embedded = def.loaded.get_or_init(|| {
                let path = def.file_path.as_deref()?;
                let bytes = self.archive.read(path, self.limit).ok()?;
                Font::from_bytes(Arc::from(bytes), 0).ok()
            });
            if let Some(font) = embedded {
                return TextFont::Font(font.clone());
            }
            let query = FallbackQuery {
                weight: if def.bold { 700 } else { 400 },
                italic: def.italic,
                ..FallbackQuery::default()
            };
            if let Some(found) = self
                .fonts
                .find(&def.name, &query)
                .or_else(|| self.fonts.find(&def.family, &query))
            {
                return TextFont::Font(found);
            }
            return TextFont::Program(Arc::new(OfdFallbackGlyphs {
                name: def.name.clone(),
            }));
        }
        TextFont::Program(Arc::new(OfdFallbackGlyphs {
            name: "OFD-Default".to_owned(),
        }))
    }

    fn render_content_xml(
        &self,
        content_path: &str,
        root: Node<'_>,
        builder: &mut rupdf_display::DisplayListBuilder,
        cancel: &CancelToken,
    ) -> Result<(), PageError> {
        // Render background templates first.
        for tpl in root.elements().filter(|n| n.local_name() == "Template") {
            let z_order = tpl.attr("ZOrder").unwrap_or("Background");
            if z_order.eq_ignore_ascii_case("Background")
                && let Some(id) = tpl.attr("TemplateID")
                && let Some(tpl_path) = self.templates.get(id)
                && let Some(tpl_doc) =
                    read_xml(&self.archive, tpl_path, self.limit, &self.diagnostics)
                && let Some(tpl_root) = tpl_doc.root()
            {
                self.render_layers(tpl_path, tpl_root, builder, cancel)?;
            }
        }

        self.render_layers(content_path, root, builder, cancel)?;

        // Render foreground templates on top.
        for tpl in root.elements().filter(|n| n.local_name() == "Template") {
            let z_order = tpl.attr("ZOrder").unwrap_or("Background");
            if z_order.eq_ignore_ascii_case("Foreground")
                && let Some(id) = tpl.attr("TemplateID")
                && let Some(tpl_path) = self.templates.get(id)
                && let Some(tpl_doc) =
                    read_xml(&self.archive, tpl_path, self.limit, &self.diagnostics)
                && let Some(tpl_root) = tpl_doc.root()
            {
                self.render_layers(tpl_path, tpl_root, builder, cancel)?;
            }
        }
        Ok(())
    }

    fn render_layers(
        &self,
        part_path: &str,
        root: Node<'_>,
        builder: &mut rupdf_display::DisplayListBuilder,
        cancel: &CancelToken,
    ) -> Result<(), PageError> {
        let Some(content) = root.child("Content") else {
            return Ok(());
        };
        let layers: Vec<Node<'_>> = content
            .elements()
            .filter(|n| n.local_name() == "Layer")
            .collect();
        for pass in ["Background", "Body", "Foreground"] {
            for &layer in &layers {
                let ty = layer.attr("Type").unwrap_or("Body");
                if ty.eq_ignore_ascii_case(pass) {
                    self.render_objects(part_path, layer, Matrix::IDENTITY, 0, builder, cancel)?;
                }
            }
        }
        Ok(())
    }

    fn render_objects(
        &self,
        part_path: &str,
        container: Node<'_>,
        parent_mm: Matrix,
        depth: usize,
        builder: &mut rupdf_display::DisplayListBuilder,
        cancel: &CancelToken,
    ) -> Result<(), PageError> {
        if depth >= MAX_BLOCK_DEPTH {
            return Ok(());
        }
        for node in container.elements() {
            cancel.check()?;
            match node.local_name() {
                "TextObject" => self.render_text_object(node, parent_mm, builder),
                "PathObject" => self.render_path_object(node, parent_mm, builder),
                "ImageObject" => self.render_image_object(part_path, node, parent_mm, builder),
                "PageBlock" => {
                    let local = object_origin_matrix(node);
                    self.render_objects(
                        part_path,
                        node,
                        local.concat(parent_mm),
                        depth + 1,
                        builder,
                        cancel,
                    )?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn render_text_object(
        &self,
        node: Node<'_>,
        parent_mm: Matrix,
        builder: &mut rupdf_display::DisplayListBuilder,
    ) {
        let Some(boundary) = node.attr("Boundary").and_then(parse_box_mm) else {
            return;
        };
        let size_mm = node
            .attr("Size")
            .and_then(|s| s.trim().parse::<f32>().ok())
            .filter(|&v| v > 0.0 && v.is_finite())
            .unwrap_or(3.5);
        let font_id = node.attr("Font").unwrap_or("");
        let text_font = self.resolve_font(font_id);
        let ctm = node
            .attr("CTM")
            .and_then(parse_ctm)
            .unwrap_or(Matrix::IDENTITY);

        let object_to_page = ctm
            .concat(Matrix::translate(boundary.x0, boundary.y0))
            .concat(parent_mm)
            .concat(Matrix::scale(MM_TO_PT, MM_TO_PT));
        let glyph_matrix = Matrix::new(size_mm, 0.0, 0.0, -size_mm, 0.0, 0.0);

        let mut spans = Vec::new();
        for code in node.elements().filter(|n| n.local_name() == "TextCode") {
            let content = code.text();
            if content.is_empty() {
                continue;
            }
            let mut x = code
                .attr("X")
                .and_then(|s| s.trim().parse::<f32>().ok())
                .unwrap_or(0.0);
            let mut y = code
                .attr("Y")
                .and_then(|s| s.trim().parse::<f32>().ok())
                .unwrap_or(size_mm);
            let dx = code
                .attr("DeltaX")
                .map(parse_ofd_deltas)
                .unwrap_or_default();
            let dy = code
                .attr("DeltaY")
                .map(parse_ofd_deltas)
                .unwrap_or_default();

            let mut span = TextSpan::new(text_font.clone(), glyph_matrix, WritingMode::Horizontal);
            let mut utf8 = [0_u8; 4];
            for (idx, ch) in content.chars().enumerate() {
                let (glyph_id, default_adv_em) = match &text_font {
                    TextFont::Font(font) => {
                        let gid = font.glyph_for_char(ch).unwrap_or(GlyphId::NOTDEF);
                        let adv = font.advance(gid, WritingMode::Horizontal);
                        (Some(gid), if adv > 0.0 { adv } else { 0.55 })
                    }
                    TextFont::Program(_) => (Some(GlyphId(u32::from(ch))), 0.55),
                };
                let step_x = dx.get(idx).copied().unwrap_or(default_adv_em * size_mm);
                let step_y = dy.get(idx).copied().unwrap_or(0.0);
                let adv_em = (step_x / size_mm).abs().max(0.01);
                let s = ch.encode_utf8(&mut utf8);
                span.push(glyph_id, Point::new(x, y), adv_em, u32::from(ch), s);
                x += step_x;
                y += step_y;
            }
            if !span.glyphs.is_empty() {
                spans.push(span);
            }
        }
        if spans.is_empty() {
            return;
        }

        let alpha = parse_alpha(node.attr("Alpha"));
        let fill_paint = node
            .child("FillColor")
            .and_then(|c| self.parse_ofd_color(c, alpha))
            .unwrap_or_else(|| Paint::gray(0.0).with_alpha(alpha));
        let do_fill = !node
            .attr("Fill")
            .is_some_and(|v| v.eq_ignore_ascii_case("false"));
        let do_stroke = node
            .attr("Stroke")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));

        let text = Arc::new(Text { spans });
        if do_fill {
            builder.push(Event::FillText {
                text: Arc::clone(&text),
                transform: object_to_page,
                paint: fill_paint,
            });
        }
        if do_stroke {
            let stroke_paint = node
                .child("StrokeColor")
                .and_then(|c| self.parse_ofd_color(c, alpha))
                .unwrap_or_else(|| Paint::gray(0.0).with_alpha(alpha));
            let line_w = node
                .attr("LineWidth")
                .and_then(|s| s.trim().parse::<f32>().ok())
                .unwrap_or(0.353);
            let style = Arc::new(StrokeStyle {
                width: line_w,
                ..StrokeStyle::default()
            });
            builder.push(Event::StrokeText {
                text,
                style,
                transform: object_to_page,
                paint: stroke_paint,
            });
        }
    }

    fn render_path_object(
        &self,
        node: Node<'_>,
        parent_mm: Matrix,
        builder: &mut rupdf_display::DisplayListBuilder,
    ) {
        let Some(boundary) = node.attr("Boundary").and_then(parse_box_mm) else {
            return;
        };
        let Some(abbr) = node.child("AbbreviatedData") else {
            return;
        };
        let path = parse_ofd_abbreviated_data(&abbr.text());
        if path.is_empty() {
            return;
        }
        let path = Arc::new(path);
        let ctm = node
            .attr("CTM")
            .and_then(parse_ctm)
            .unwrap_or(Matrix::IDENTITY);
        let transform = ctm
            .concat(Matrix::translate(boundary.x0, boundary.y0))
            .concat(parent_mm)
            .concat(Matrix::scale(MM_TO_PT, MM_TO_PT));
        let alpha = parse_alpha(node.attr("Alpha"));
        let rule = match node.attr("Rule") {
            Some(r) if r.eq_ignore_ascii_case("Even-Odd") => FillRule::EvenOdd,
            _ => FillRule::NonZero,
        };
        let do_fill = node
            .attr("Fill")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let do_stroke = !node
            .attr("Stroke")
            .is_some_and(|v| v.eq_ignore_ascii_case("false"));

        if do_fill {
            let paint = node
                .child("FillColor")
                .and_then(|c| self.parse_ofd_color(c, alpha))
                .unwrap_or_else(|| Paint::gray(0.0).with_alpha(alpha));
            builder.push(Event::FillPath {
                path: Arc::clone(&path),
                rule,
                transform,
                paint,
            });
        }
        if do_stroke {
            let paint = node
                .child("StrokeColor")
                .and_then(|c| self.parse_ofd_color(c, alpha))
                .unwrap_or_else(|| Paint::gray(0.0).with_alpha(alpha));
            let width = node
                .attr("LineWidth")
                .and_then(|s| s.trim().parse::<f32>().ok())
                .filter(|&w| w >= 0.0 && w.is_finite())
                .unwrap_or(0.353);
            let cap = match node.attr("Cap") {
                Some("Round") => LineCap::Round,
                Some("Square") => LineCap::Square,
                _ => LineCap::Butt,
            };
            let join = match node.attr("Join") {
                Some("Round") => LineJoin::Round,
                Some("Bevel") => LineJoin::Bevel,
                _ => LineJoin::Miter,
            };
            let miter_limit = node
                .attr("MiterLimit")
                .and_then(|s| s.trim().parse::<f32>().ok())
                .filter(|&m| m > 0.0 && m.is_finite())
                .unwrap_or(4.234);
            let dash_phase = node
                .attr("DashOffset")
                .and_then(|s| s.trim().parse::<f32>().ok())
                .unwrap_or(0.0);
            let dashes: Arc<[f32]> = node
                .attr("DashPattern")
                .map(geometry::numbers)
                .unwrap_or_default()
                .into();
            let style = Arc::new(StrokeStyle {
                width,
                start_cap: cap,
                dash_cap: cap,
                end_cap: cap,
                join,
                miter_limit,
                dash_phase,
                dashes,
                adjust: false,
            });
            builder.push(Event::StrokePath {
                path,
                style,
                transform,
                paint,
            });
        }
    }

    fn render_image_object(
        &self,
        part_path: &str,
        node: Node<'_>,
        parent_mm: Matrix,
        builder: &mut rupdf_display::DisplayListBuilder,
    ) {
        let Some(boundary) = node.attr("Boundary").and_then(parse_box_mm) else {
            return;
        };
        let Some(res_id) = node.attr("ResourceID") else {
            return;
        };
        let Some(media_path) = self.res_media.get(res_id) else {
            self.diagnostics
                .warn(format!("{part_path}: missing OFD media resource {res_id}"));
            return;
        };
        let Ok(bytes) = self.archive.read(media_path, self.limit) else {
            self.diagnostics
                .warn(format!("{part_path}: unreadable OFD image {media_path}"));
            return;
        };
        let Ok(picture) = Picture::load(Arc::from(bytes), 0, None, &self.diagnostics) else {
            self.diagnostics
                .warn(format!("{part_path}: unsupported OFD image {media_path}"));
            return;
        };
        let alpha = parse_alpha(node.attr("Alpha"));
        let ctm = node
            .attr("CTM")
            .and_then(parse_ctm)
            .unwrap_or_else(|| Matrix::scale(boundary.width(), boundary.height()));
        let transform = ctm
            .concat(Matrix::translate(boundary.x0, boundary.y0))
            .concat(parent_mm)
            .concat(Matrix::scale(MM_TO_PT, MM_TO_PT));
        builder.push(picture.event(
            Rect::new(0.0, 0.0, 1.0, 1.0),
            transform,
            alpha,
            Interpolation::Automatic,
        ));
    }

    fn parse_ofd_color(&self, node: Node<'_>, parent_alpha: f32) -> Option<Paint> {
        let nums = geometry::numbers(node.attr("Value")?);
        let alpha = node
            .attr("Alpha")
            .map(|a| parse_alpha(Some(a)) * parent_alpha)
            .unwrap_or(parent_alpha);
        let cs = node
            .attr("ColorSpace")
            .and_then(|id| self.res_colorspaces.get(id).copied());
        let norm = |v: f32| (v / 255.0).clamp(0.0, 1.0);
        let paint = match (cs, nums.as_slice()) {
            (Some(OfdColorSpaceKind::Cmyk), &[c, m, y, k, ..]) => {
                Paint::cmyk(norm(c), norm(m), norm(y), norm(k))
            }
            (Some(OfdColorSpaceKind::Gray), &[g, ..]) => Paint::gray(norm(g)),
            (_, &[r, g, b, ..]) => Paint::rgb(norm(r), norm(g), norm(b)),
            (_, &[g]) => Paint::gray(norm(g)),
            _ => return None,
        };
        Some(paint.with_alpha(alpha))
    }
}

impl PagedDocument for OfdDocument {
    fn format(&self) -> DocumentFormat {
        DocumentFormat::Ofd
    }

    fn page_count(&self, _cancel: &CancelToken) -> Result<usize, PageError> {
        Ok(self.pages.len())
    }

    fn page_size(&self, page: usize) -> Result<(f32, f32), PageError> {
        let info = self.pages.get(page).ok_or(PageError::NoSuchPage(page))?;
        if let Some(sz) = info.size.get() {
            return Ok(*sz);
        }
        let doc = read_xml(
            &self.archive,
            &info.content_path,
            self.limit,
            &self.diagnostics,
        );
        Ok(self.resolve_page_size(info, doc.as_ref()))
    }

    fn display_list(
        &self,
        page: usize,
        options: &PageOptions,
    ) -> Result<Arc<DisplayList>, PageError> {
        options.cancel.check()?;
        let info = self.pages.get(page).ok_or(PageError::NoSuchPage(page))?;
        let doc = read_xml(
            &self.archive,
            &info.content_path,
            self.limit,
            &self.diagnostics,
        )
        .ok_or_else(|| PageError::from(ReflowError::Corrupt("unreadable OFD page XML")))?;
        let (w, h) = self.resolve_page_size(info, Some(&doc));
        let mut builder = DisplayList::builder(Rect::new(0.0, 0.0, w, h));
        if let Some(root) = doc.root() {
            self.render_content_xml(&info.content_path, root, &mut builder, &options.cancel)?;
        }
        Ok(Arc::new(builder.finish()))
    }

    fn links(&self, page: usize) -> Result<Vec<Link>, PageError> {
        if page >= self.pages.len() {
            return Err(PageError::NoSuchPage(page));
        }
        Ok(Vec::new())
    }

    fn outline(&self) -> Vec<OutlineItem> {
        self.outline.clone()
    }

    fn named_destination(&self, name: &str) -> Option<Destination> {
        self.page_ids.get(name).copied().map(Destination::page_top)
    }

    fn metadata(&self, key: MetadataKey) -> Option<String> {
        self.metadata
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.clone())
    }

    fn take_warnings(&self) -> Vec<String> {
        self.diagnostics.take()
    }
}

// ===========================================================================
// OFD XML & Geometry Parsers
// ===========================================================================

fn read_xml(
    archive: &ZipArchive,
    path: &str,
    limit: usize,
    diagnostics: &Diagnostics,
) -> Option<Document> {
    let bytes = archive.read(path, limit).ok()?;
    let doc = Document::parse_lenient(&bytes);
    if let Some(warn) = doc.warnings().first() {
        diagnostics.warn(format!("{path}: {warn}"));
    }
    Some(doc)
}

fn parse_doc_info(doc_body: Node<'_>) -> Vec<(MetadataKey, String)> {
    let mut out = Vec::new();
    let Some(info) = doc_body.find("DocInfo") else {
        return out;
    };
    for elem in info.elements() {
        let key = match elem.local_name() {
            "Title" => MetadataKey::Title,
            "Author" => MetadataKey::Author,
            "Subject" => MetadataKey::Subject,
            "Creator" => MetadataKey::Creator,
            "CreationDate" => MetadataKey::CreationDate,
            "ModDate" => MetadataKey::ModificationDate,
            "Keywords" => {
                let words: Vec<String> = elem
                    .elements()
                    .filter(|k| k.local_name() == "Keyword")
                    .map(|k| k.text().trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
                if !words.is_empty() {
                    out.push((MetadataKey::Keywords, words.join(", ")));
                }
                continue;
            }
            _ => continue,
        };
        let val = elem.text().trim().to_owned();
        if !val.is_empty() {
            out.push((key, val));
        }
    }
    out
}

fn load_resource_file(
    archive: &ZipArchive,
    res_path: &str,
    limit: usize,
    diagnostics: &Diagnostics,
    fonts: &mut HashMap<String, OfdFontDef>,
    media: &mut HashMap<String, String>,
    colorspaces: &mut HashMap<String, OfdColorSpaceKind>,
) {
    let Some(doc) = read_xml(archive, res_path, limit, diagnostics) else {
        return;
    };
    let Some(root) = doc.root() else {
        return;
    };
    let base_loc = root.attr("BaseLoc").unwrap_or("");
    let base_anchor = if base_loc.is_empty() {
        res_path.to_owned()
    } else {
        uri::resolve(res_path, &format!("{}/_", base_loc.trim_end_matches('/')))
            .unwrap_or_else(|| res_path.to_owned())
    };

    for font_node in root.find_all("Font") {
        let Some(id) = font_node.attr("ID") else {
            continue;
        };
        let name = font_node.attr("FontName").unwrap_or("OFD-Font").to_owned();
        let family = font_node.attr("FamilyName").unwrap_or(&name).to_owned();
        let bold = font_node
            .attr("Bold")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let italic = font_node
            .attr("Italic")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let file_path = font_node
            .child("FontFile")
            .map(|n| n.text().trim().to_owned())
            .filter(|s| !s.is_empty())
            .and_then(|rel| uri::resolve(&base_anchor, &rel));
        fonts.insert(
            id.to_owned(),
            OfdFontDef {
                name,
                family,
                bold,
                italic,
                file_path,
                loaded: OnceLock::new(),
            },
        );
    }

    for cs_node in root.find_all("ColorSpace") {
        let Some(id) = cs_node.attr("ID") else {
            continue;
        };
        let kind = match cs_node.attr("Type") {
            Some("CMYK") => OfdColorSpaceKind::Cmyk,
            Some("GRAY" | "Gray") => OfdColorSpaceKind::Gray,
            _ => OfdColorSpaceKind::Rgb,
        };
        colorspaces.insert(id.to_owned(), kind);
    }

    for mm_node in root.find_all("MultiMedia") {
        let Some(id) = mm_node.attr("ID") else {
            continue;
        };
        if let Some(rel) = mm_node
            .child("MediaFile")
            .map(|n| n.text().trim().to_owned())
            .filter(|s| !s.is_empty())
            && let Some(resolved) = uri::resolve(&base_anchor, &rel)
        {
            media.insert(id.to_owned(), resolved);
        }
    }
}

fn parse_outlines(
    container: Node<'_>,
    page_ids: &HashMap<String, usize>,
    depth: usize,
) -> Vec<OutlineItem> {
    if depth >= MAX_OUTLINE_DEPTH {
        return Vec::new();
    }
    let mut items = Vec::new();
    for elem in container
        .elements()
        .filter(|n| n.local_name() == "OutlineElem")
    {
        let title = elem.attr("Title").unwrap_or_default().to_owned();
        let open = elem
            .attr("Expanded")
            .is_none_or(|v| !v.eq_ignore_ascii_case("false"));
        let target = elem
            .find("Dest")
            .and_then(|dest| dest.attr("PageID"))
            .and_then(|id| page_ids.get(id).copied())
            .map(|page| LinkTarget::Internal(Destination::page_top(page)));
        let children = parse_outlines(elem, page_ids, depth + 1);
        items.push(OutlineItem {
            title,
            target,
            open,
            bold: false,
            italic: false,
            color: None,
            children,
        });
    }
    items
}

fn parse_box_mm(text: &str) -> Option<Rect> {
    let nums = geometry::numbers(text);
    let &[x, y, w, h] = nums.get(..4)? else {
        return None;
    };
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    Some(Rect::new(x, y, x + w, y + h))
}

fn parse_ctm(text: &str) -> Option<Matrix> {
    let nums = geometry::numbers(text);
    let &[a, b, c, d, e, f] = nums.get(..6)? else {
        return None;
    };
    let m = Matrix::new(a, b, c, d, e, f);
    m.is_finite().then_some(m)
}

fn object_origin_matrix(node: Node<'_>) -> Matrix {
    let Some(b) = node.attr("Boundary").and_then(parse_box_mm) else {
        return Matrix::IDENTITY;
    };
    let ctm = node
        .attr("CTM")
        .and_then(parse_ctm)
        .unwrap_or(Matrix::IDENTITY);
    ctm.concat(Matrix::translate(b.x0, b.y0))
}

fn parse_alpha(attr: Option<&str>) -> f32 {
    let Some(raw) = attr else {
        return 1.0;
    };
    raw.trim()
        .parse::<f32>()
        .ok()
        .map_or(1.0, |v| (v / 255.0).clamp(0.0, 1.0))
}

/// Parses `OFD` `DeltaX` / `DeltaY` lists, expanding `g count step` repetitions.
fn parse_ofd_deltas(text: &str) -> Vec<f32> {
    let mut out = Vec::new();
    let mut tokens = text.split_ascii_whitespace();
    while let Some(tok) = tokens.next() {
        if tok == "g" {
            let Some(count) = tokens.next().and_then(|s| s.parse::<usize>().ok()) else {
                break;
            };
            let Some(step) = tokens.next().and_then(|s| s.parse::<f32>().ok()) else {
                break;
            };
            let take = count.min(MAX_DELTA_REPEAT.saturating_sub(out.len()));
            out.resize(out.len() + take, step);
        } else if let Ok(v) = tok.parse::<f32>() {
            if out.len() >= MAX_DELTA_REPEAT {
                break;
            }
            out.push(v);
        }
    }
    out
}

/// Parses `OFD` `AbbreviatedData` path commands (`S`, `M`, `L`, `Q`, `B`, `A`, `C`).
fn parse_ofd_abbreviated_data(text: &str) -> Path {
    let mut path = Path::new();
    let mut scanner = Scanner::new(text);

    loop {
        scanner.skip_space();
        let Some(cmd) = scanner.peek() else {
            break;
        };
        if !cmd.is_ascii_alphabetic() {
            break;
        }
        scanner.skip_byte();
        match cmd {
            b'S' | b'M' => {
                let (Some(x), Some(y)) = (scanner.number(), scanner.number()) else {
                    break;
                };
                path.move_to(Point::new(x, y));
            }
            b'L' => {
                let (Some(x), Some(y)) = (scanner.number(), scanner.number()) else {
                    break;
                };
                path.line_to(Point::new(x, y));
            }
            b'Q' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                ) else {
                    break;
                };
                path.quad_to(Point::new(x1, y1), Point::new(x2, y2));
            }
            b'B' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x3), Some(y3)) = (
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                ) else {
                    break;
                };
                path.curve_to(Point::new(x1, y1), Point::new(x2, y2), Point::new(x3, y3));
            }
            b'A' => {
                let (Some(rx), Some(ry), Some(angle), Some(large), Some(sweep), Some(x), Some(y)) = (
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                ) else {
                    break;
                };
                let arc = geometry::Arc {
                    radii: Point::new(rx, ry),
                    rotation: angle,
                    is_large: large != 0.0,
                    is_clockwise: sweep != 0.0,
                    end: Point::new(x, y),
                };
                arc.draw(&mut path);
            }
            b'C' => {
                path.close();
            }
            _ => break,
        }
    }
    path
}

const _: () = {
    const fn assert_shared<T: Send + Sync + 'static>() {}
    assert_shared::<OfdDocument>();
};

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds an uncompressed stored `ZIP` archive suitable for `ZipArchive::new`.
    fn build_stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        fn crc32(data: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFF_u32;
            for &b in data {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    let mask = (crc & 1).wrapping_neg();
                    crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
                }
            }
            !crc
        }

        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, content) in files {
            let crc = crc32(content);
            let len = content.len() as u32;
            let name_len = name.len() as u16;
            let local_offset = out.len() as u32;

            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes()); // stored
            out.extend_from_slice(&0_u32.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0_u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(content);

            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&20_u16.to_le_bytes());
            cd.extend_from_slice(&20_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u32.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&len.to_le_bytes());
            cd.extend_from_slice(&len.to_le_bytes());
            cd.extend_from_slice(&name_len.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u32.to_le_bytes());
            cd.extend_from_slice(&local_offset.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out
    }

    #[test]
    fn opens_synthetic_ofd_invoice_with_text_paths_image_and_outline() {
        let ofd_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016" Version="1.1" DocType="OFD">
  <ofd:DocBody>
    <ofd:DocInfo>
      <ofd:Title>Electronic VAT Invoice</ofd:Title>
      <ofd:Author>RuPDF Billing</ofd:Author>
    </ofd:DocInfo>
    <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
  </ofd:DocBody>
</ofd:OFD>"#;

        let doc_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:CommonData>
    <ofd:PageArea><ofd:PhysicalBox>0 0 210 140</ofd:PhysicalBox></ofd:PageArea>
    <ofd:PublicRes>PublicRes.xml</ofd:PublicRes>
    <ofd:DocumentRes>DocumentRes.xml</ofd:DocumentRes>
  </ofd:CommonData>
  <ofd:Pages>
    <ofd:Page ID="10" BaseLoc="Pages/Page_0/Content.xml"/>
  </ofd:Pages>
  <ofd:Outlines>
    <ofd:OutlineElem Title="Invoice Page 1" Expanded="true">
      <ofd:Actions><ofd:Action Event="CLICK"><ofd:Goto><ofd:Dest PageID="10"/></ofd:Goto></ofd:Action></ofd:Actions>
    </ofd:OutlineElem>
  </ofd:Outlines>
</ofd:Document>"#;

        let public_res = br#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Res xmlns:ofd="http://www.ofdspec.org/2016" BaseLoc="Res">
  <ofd:Fonts>
    <ofd:Font ID="1" FontName="SimSun" FamilyName="SimSun"/>
  </ofd:Fonts>
  <ofd:ColorSpaces>
    <ofd:ColorSpace ID="2" Type="RGB"/>
  </ofd:ColorSpaces>
</ofd:Res>"#;

        let doc_res = br#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Res xmlns:ofd="http://www.ofdspec.org/2016" BaseLoc="Res">
  <ofd:MultiMedias>
    <ofd:MultiMedia ID="5" Type="Image" Format="PNM">
      <ofd:MediaFile>stamp.ppm</ofd:MediaFile>
    </ofd:MultiMedia>
  </ofd:MultiMedias>
</ofd:Res>"#;

        let page_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content>
    <ofd:Layer ID="1" Type="Body">
      <ofd:PathObject ID="2" Boundary="10 10 190 120" Stroke="true" Fill="false" LineWidth="0.5">
        <ofd:StrokeColor Value="180 20 20" ColorSpace="2"/>
        <ofd:AbbreviatedData>S 0 0 L 190 0 L 190 120 Q 95 130 0 120 B 0 80 0 40 0 0 A 5 5 0 0 1 5 5 C</ofd:AbbreviatedData>
      </ofd:PathObject>
      <ofd:TextObject ID="3" Boundary="20 20 120 12" Font="1" Size="5">
        <ofd:FillColor Value="0 0 0" ColorSpace="2"/>
        <ofd:TextCode X="0" Y="5" DeltaX="g 5 3.0">INVOICE</ofd:TextCode>
      </ofd:TextObject>
      <ofd:ImageObject ID="4" Boundary="150 15 20 20" ResourceID="5"/>
    </ofd:Layer>
  </ofd:Content>
</ofd:Page>"#;

        let stamp_ppm = b"P6\n2 2\n255\n\xC0\x10\x10\xC0\x10\x10\xC0\x10\x10\xC0\x10\x10";

        let zip = build_stored_zip(&[
            ("OFD.xml", ofd_xml),
            ("Doc_0/Document.xml", doc_xml),
            ("Doc_0/PublicRes.xml", public_res),
            ("Doc_0/DocumentRes.xml", doc_res),
            ("Doc_0/Res/stamp.ppm", stamp_ppm),
            ("Doc_0/Pages/Page_0/Content.xml", page_xml),
        ]);

        let doc = OfdDocument::open(Arc::from(zip), &OpenOptions::default())
            .expect("synthetic OFD opens");
        assert_eq!(doc.format(), DocumentFormat::Ofd);
        assert_eq!(doc.page_count(&CancelToken::new()).ok(), Some(1));
        assert_eq!(
            doc.metadata(MetadataKey::Title).as_deref(),
            Some("Electronic VAT Invoice")
        );
        assert_eq!(
            doc.metadata(MetadataKey::Author).as_deref(),
            Some("RuPDF Billing")
        );

        let (w_pt, h_pt) = doc.page_size(0).expect("page size");
        assert!((w_pt - 210.0 * MM_TO_PT).abs() < 0.05);
        assert!((h_pt - 140.0 * MM_TO_PT).abs() < 0.05);

        let outline = doc.outline();
        assert_eq!(outline.len(), 1);
        assert_eq!(outline[0].title, "Invoice Page 1");
        assert_eq!(
            outline[0].target,
            Some(LinkTarget::Internal(Destination::page_top(0)))
        );

        let list = doc
            .display_list(0, &PageOptions::default())
            .expect("page display list");
        let events: Vec<&Event> = list.events().collect();
        assert!(events.iter().any(|e| matches!(e, Event::StrokePath { .. })));
        assert!(events.iter().any(|e| matches!(e, Event::FillImage { .. })));
        let text_event = events.iter().find_map(|e| match e {
            Event::FillText { text, .. } => Some(text),
            _ => None,
        });
        let text = text_event.expect("OFD TextObject emitted FillText");
        assert_eq!(text.spans[0].text(), "INVOICE");
    }

    #[test]
    fn parses_ofd_delta_shorthand_and_abbreviated_data() {
        assert_eq!(parse_ofd_deltas("g 3 2.5 1.0"), vec![2.5, 2.5, 2.5, 1.0]);
        let path = parse_ofd_abbreviated_data("M 0 0 L 10 0 Q 15 5 10 10 B 8 12 2 12 0 10 C");
        assert!(!path.is_empty());
        assert!(path.bounds().width() >= 10.0);
    }
}
