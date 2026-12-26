//! `OpenDocument` Presentation (`ODP`, OASIS ODF 1.2 / 1.3).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_core::archive::normalize_name;
use rupdf_core::xml::{Node, NodeKind, escape_attribute};
use rupdf_display::{MetadataKey, PagedDocument};

use super::super::markup::{self, Css, Pt, address, identifier, length, push_text, squeeze};
use super::super::package::Package;
use super::odt::{
    OdfPageLayout, OdfStyles, StylePart, TextPos, odf_shape_style_names, render_odf_vector_svg,
};
use super::{
    MAX_COLS, MAX_DEPTH, MAX_ROWS, MAX_SHAPES, MAX_SLIDES, NotesPlacement, attr_local,
    check_manifest_encryption, odf_metadata,
};
use crate::html::{Book, Chapter, HtmlSource, PageSizing, TocEntry};
use crate::{OpenOptions, ReflowError};

/// Most whitespace characters expanded by a single `<text:s text:c="..."/>`.
const MAX_SPACES: usize = 256;

/// Base style sheet for `ODP` slide chapters.
const SLIDE_CSS: &str = "html, body { margin: 0; padding: 0; font-family: sans-serif; font-size: 16pt; }
div.slide { position: relative; overflow: hidden; box-sizing: border-box; background-color: #ffffff; }
div.shape { position: absolute; box-sizing: border-box; overflow: hidden; padding: 3pt 5pt; }
div.shape p { margin: 0 0 4pt 0; }
table.odp-table { border-collapse: collapse; width: 100%; height: 100%; table-layout: fixed; }
table.odp-table td { border: 0.75pt solid #888; padding: 3pt 5pt; vertical-align: middle; font-size: 12pt; }
div.notes { padding: 24pt; font-size: 11pt; line-height: 1.4; }
div.notes h3 { margin: 10pt 0 4pt 0; font-size: 13pt; }";

/// Settings specific to opening an `ODP` presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub struct OdpOptions {
    /// Where speaker notes are placed.
    pub notes: NotesPlacement,
}

/// Opens an `OpenDocument` presentation (`.odp`) using `options.office` settings.
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] if `META-INF/manifest.xml` marks the package as encrypted,
/// or [`ReflowError::Corrupt`] if `content.xml` or its `office:presentation` body is missing.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let odp_options = OdpOptions {
        notes: options.office.notes,
    };
    open_with(data, &odp_options, options)
}

/// Opens an `OpenDocument` presentation (`.odp`) with explicit [`OdpOptions`].
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] if `META-INF/manifest.xml` marks the package as encrypted,
/// or [`ReflowError::Corrupt`] if `content.xml` or its `office:presentation` body is missing.
pub fn open_with(
    data: Arc<[u8]>,
    odp_options: &OdpOptions,
    options: &OpenOptions,
) -> Result<Arc<dyn PagedDocument>, ReflowError> {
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

    // Map master page names -> (page layout, optional background color, master node).
    let mut masters: HashMap<String, MasterPage<'_>> = HashMap::new();
    if let Some(ms) = styles_doc
        .as_ref()
        .and_then(|d| d.root())
        .and_then(|r| r.child("master-styles"))
    {
        for mp in ms.elements().filter(|n| n.matches("master-page")) {
            let Some(name) = attr_local(mp, "name") else {
                continue;
            };
            let layout = attr_local(mp, "page-layout-name")
                .and_then(|ln| styles.page_layouts.get(ln))
                .cloned();
            let bg = attr_local(mp, "style-name")
                .and_then(|sn| drawing_page_bg(styles_doc.as_ref().and_then(|d| d.root()), sn));
            masters.insert(
                name.to_owned(),
                MasterPage {
                    layout,
                    bg,
                    node: mp,
                },
            );
        }
    }

    let default_layout = styles
        .page_layouts
        .values()
        .next()
        .cloned()
        .unwrap_or(OdfPageLayout {
            width: 793.7,
            height: 595.3,
            margin_top: 0.0,
            margin_right: 0.0,
            margin_bottom: 0.0,
            margin_left: 0.0,
        });

    let pres = content_root
        .child("body")
        .and_then(|b| b.child("presentation"))
        .ok_or(ReflowError::Corrupt(
            "missing office:presentation in content.xml",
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
    let mut collected_notes: Vec<(usize, String, String)> = Vec::new();
    let mut slide_num = 0_usize;

    for page in pres
        .elements()
        .filter(|n| n.matches("page"))
        .take(MAX_SLIDES)
    {
        if !options.office.include_hidden && attr_local(page, "visibility") == Some("hidden") {
            continue;
        }
        slide_num += 1;
        let master = attr_local(page, "master-page-name").and_then(|n| masters.get(n));
        let layout = master
            .and_then(|m| m.layout.as_ref())
            .unwrap_or(&default_layout);
        let (slide_w, slide_h) = (
            layout.width.clamp(72.0, 14_400.0),
            layout.height.clamp(72.0, 14_400.0),
        );

        let page_bg = attr_local(page, "style-name")
            .and_then(|sn| drawing_page_bg(Some(content_root), sn))
            .or_else(|| master.and_then(|m| m.bg.clone()));

        let mut slide_css = Css::default();
        slide_css.set("width", Pt(slide_w));
        slide_css.set("height", Pt(slide_h));
        if let Some(bg) = page_bg {
            slide_css.set("background-color", bg);
        }

        let mut inner = String::new();
        let mut shapes_left = MAX_SHAPES;
        if let Some(mp) = master {
            render_page_children(
                mp.node,
                &package,
                &styles,
                true,
                &mut inner,
                0,
                &mut shapes_left,
            );
        }
        render_page_children(
            page,
            &package,
            &styles,
            false,
            &mut inner,
            0,
            &mut shapes_left,
        );

        let label = extract_slide_title(page)
            .or_else(|| {
                attr_local(page, "name")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| format!("Slide {slide_num}"));
        let chapter_path = format!("slides/slide{slide_num}.xhtml");
        let body = format!(
            "<div class=\"slide\"{}>{inner}</div>",
            slide_css.attribute()
        );
        let mut source = HtmlSource::xhtml(
            markup::document(
                if doc_title.is_empty() {
                    &label
                } else {
                    doc_title
                },
                language,
                "",
                &body,
            ),
            chapter_path.clone(),
        );
        source.css.push(SLIDE_CSS.to_owned());
        source.page = PageSizing::Fixed {
            width: slide_w,
            height: slide_h,
        };
        chapters.push(Chapter::new(source));
        toc.push(TocEntry::new(label.clone(), format!("/{chapter_path}")));

        if odp_options.notes != NotesPlacement::Omit
            && let Some(notes_node) = page.child("notes")
            && let Some(notes_text) = extract_notes_text(notes_node)
        {
            match odp_options.notes {
                NotesPlacement::AfterEachSlide => {
                    let mut nh = String::from("<div class=\"notes\"><h3>");
                    push_text(&mut nh, &format!("Notes - {label}"));
                    nh.push_str("</h3>");
                    for line in notes_text.lines() {
                        nh.push_str("<p>");
                        push_text(&mut nh, line);
                        nh.push_str("</p>");
                    }
                    nh.push_str("</div>");
                    let mut nsrc = HtmlSource::xhtml(
                        markup::document(&label, language, "", &nh),
                        format!("slides/notes{slide_num}.xhtml"),
                    );
                    nsrc.css.push(SLIDE_CSS.to_owned());
                    nsrc.page = PageSizing::Document;
                    chapters.push(Chapter::new(nsrc));
                }
                NotesPlacement::AfterPresentation => {
                    collected_notes.push((slide_num, label, notes_text));
                }
                NotesPlacement::Omit => {}
            }
        }
    }

    if chapters.is_empty() {
        return Err(ReflowError::Corrupt(
            "the presentation has no readable slides",
        ));
    }

    if !collected_notes.is_empty() {
        let mut nh = String::from("<div class=\"notes\"><h2>Slide Notes</h2>");
        for (num, label, text) in collected_notes {
            nh.push_str("<h3>");
            push_text(&mut nh, &format!("Slide {num}: {label}"));
            nh.push_str("</h3>");
            for line in text.lines() {
                nh.push_str("<p>");
                push_text(&mut nh, line);
                nh.push_str("</p>");
            }
        }
        nh.push_str("</div>");
        let mut nsrc = HtmlSource::xhtml(
            markup::document("Slide Notes", language, "", &nh),
            "slides/notes.xhtml",
        );
        nsrc.css.push(SLIDE_CSS.to_owned());
        nsrc.page = PageSizing::Document;
        chapters.push(Chapter::new(nsrc));
        toc.push(TocEntry::new("Slide Notes", "/slides/notes.xhtml"));
    }

    let mut builder = Book::builder(DocumentFormat::Odp)
        .chapters(chapters)
        .resources(Arc::clone(&package.archive))
        .toc(toc);
    for (key, value) in metadata {
        builder = builder.metadata(key, value);
    }
    Ok(Arc::new(builder.build(options)))
}

struct MasterPage<'doc> {
    layout: Option<OdfPageLayout>,
    bg: Option<String>,
    node: Node<'doc>,
}

fn drawing_page_bg(root: Option<Node<'_>>, style_name: &str) -> Option<String> {
    let root = root?;
    for container in ["automatic-styles", "styles"] {
        let Some(c) = root.child(container) else {
            continue;
        };
        for st in c.elements().filter(|n| n.matches("style")) {
            if attr_local(st, "name") == Some(style_name)
                && let Some(dp) = st.child("drawing-page-properties")
                && attr_local(dp, "fill") != Some("none")
                && let Some(color) = attr_local(dp, "fill-color")
            {
                return Some(color.to_owned());
            }
        }
    }
    None
}

fn extract_slide_title(page: Node<'_>) -> Option<String> {
    for frame in page.elements().filter(|n| n.matches("frame")) {
        if attr_local(frame, "class") == Some("title") {
            let text = squeeze(&text_without_annotations(frame));
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

fn extract_notes_text(notes: Node<'_>) -> Option<String> {
    let mut lines = Vec::new();
    for frame in notes.elements().filter(|n| n.matches("frame")) {
        if attr_local(frame, "class") == Some("notes")
            && let Some(tb) = frame.child("text-box")
        {
            for p in tb.elements().filter(|n| n.matches("p")) {
                let text = squeeze(&text_without_annotations(p));
                if !text.is_empty() {
                    lines.push(text);
                }
            }
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn text_without_annotations(node: Node<'_>) -> String {
    fn walk(cur: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        for child in cur.children() {
            match child.kind() {
                NodeKind::Text | NodeKind::CData => {
                    out.push_str(child.value().unwrap_or_default());
                }
                NodeKind::Element => {
                    if !matches!(child.local_name(), "annotation" | "tracked-changes") {
                        walk(child, out, depth + 1);
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = String::new();
    walk(node, &mut out, 0);
    out
}

fn render_page_children(
    parent: Node<'_>,
    package: &Package,
    styles: &OdfStyles,
    skip_placeholders: bool,
    out: &mut String,
    depth: usize,
    shapes_left: &mut usize,
) {
    if depth > MAX_DEPTH || *shapes_left == 0 {
        return;
    }
    for child in parent.elements() {
        if *shapes_left == 0 {
            break;
        }
        if skip_placeholders && attr_local(child, "placeholder") == Some("true") {
            continue;
        }
        match child.local_name() {
            "frame" => {
                *shapes_left -= 1;
                render_frame(child, package, styles, out, depth + 1);
            }
            "custom-shape" | "rect" | "ellipse" | "circle" | "path" | "polygon" | "polyline"
            | "connector" | "regular-polygon" => {
                *shapes_left -= 1;
                render_shape(child, styles, out);
            }
            "line" => {
                *shapes_left -= 1;
                render_line(child, styles, out);
            }
            "g" => {
                *shapes_left -= 1;
                render_page_children(
                    child,
                    package,
                    styles,
                    skip_placeholders,
                    out,
                    depth + 1,
                    shapes_left,
                );
            }
            _ => {}
        }
    }
}

/// Resolves box-level graphic styling (`fill`, `stroke`, `padding`) and bounds for a frame/shape.
fn position_css(node: Node<'_>, styles: &OdfStyles) -> Css {
    let (pres_style, draw_style, _) = odf_shape_style_names(node);
    let mut css = Css::default();
    if pres_style.is_some() {
        styles.apply_resolved_into("presentation", pres_style, StylePart::Graphic, &mut css);
    }
    if draw_style.is_some() {
        styles.apply_resolved_into("graphic", draw_style, StylePart::Graphic, &mut css);
    }

    let x = attr_local(node, "x").and_then(length);
    let y = attr_local(node, "y").and_then(length);
    let w = attr_local(node, "width").and_then(length);
    let h = attr_local(node, "height").and_then(length);

    if let (None, None, Some(x1), Some(y1), Some(x2), Some(y2)) = (
        x,
        y,
        attr_local(node, "x1").and_then(length),
        attr_local(node, "y1").and_then(length),
        attr_local(node, "x2").and_then(length),
        attr_local(node, "y2").and_then(length),
    ) {
        css.set("left", Pt(x1.min(x2)));
        css.set("top", Pt(y1.min(y2)));
        css.set("width", Pt((x1 - x2).abs().max(1.0)));
        css.set("height", Pt((y1 - y2).abs().max(1.0)));
    } else {
        if let Some(x) = x {
            css.set("left", Pt(x));
        }
        if let Some(y) = y {
            css.set("top", Pt(y));
        }
        if let Some(w) = w {
            css.set("width", Pt(w));
        }
        if let Some(h) = h {
            css.set("height", Pt(h));
        }
    }
    css
}

/// Resolves paragraph and text properties defined on a `<draw:frame>` or shape
/// (`presentation:style-name`, `draw:style-name`, `draw:text-style-name`) so inner
/// `<draw:text-box>` paragraphs inherit them while retaining per-paragraph overrides.
fn inherited_frame_para_css(node: Node<'_>, styles: &OdfStyles) -> Css {
    let (pres_style, draw_style, text_style) = odf_shape_style_names(node);
    let mut css = Css::default();
    styles.apply_resolved_into("paragraph", None, StylePart::Paragraph, &mut css);
    if pres_style.is_some() {
        styles.apply_resolved_into("presentation", pres_style, StylePart::Paragraph, &mut css);
    }
    if draw_style.is_some() {
        styles.apply_resolved_into("graphic", draw_style, StylePart::Paragraph, &mut css);
    }
    if text_style.is_some() {
        styles.apply_chain_into(text_style, StylePart::Paragraph, &mut css);
    }
    css
}

fn render_frame(
    frame: Node<'_>,
    package: &Package,
    styles: &OdfStyles,
    out: &mut String,
    depth: usize,
) {
    let css = position_css(frame, styles);
    let base_para = inherited_frame_para_css(frame, styles);

    if let Some(img) = frame.child("image")
        && let Some(href) = attr_local(img, "href")
    {
        let path = normalize_name(href);
        if package.archive.contains(&path) {
            let _ = write!(
                out,
                "<div class=\"shape\"{}><img src=\"{}\" alt=\"\" style=\"width:100%;height:100%;display:block;\"/></div>",
                css.attribute(),
                escape_attribute(&address(&path))
            );
            return;
        }
    }
    if let Some(obj) = frame.child("object")
        && let Some(href) = attr_local(obj, "href")
    {
        let math_path = normalize_name(&format!("{}/content.xml", href.trim_end_matches('/')));
        if let Some(math_doc) = package.xml(&math_path)
            && let Some(root) = math_doc.root()
            && root.matches("math")
        {
            let _ = write!(
                out,
                "<div class=\"shape\"{}>{}</div>",
                css.attribute(),
                root.to_xml()
            );
            return;
        }
    }
    if let Some(tbl) = frame.child("table") {
        let _ = write!(out, "<div class=\"shape\"{}>", css.attribute());
        render_slide_table(tbl, styles, &base_para, out);
        out.push_str("</div>");
        return;
    }
    if let Some(tb) = frame.child("text-box") {
        let _ = write!(out, "<div class=\"shape\"{}>", css.attribute());
        render_text_nodes(tb, styles, &base_para, out, depth + 1, 1, None);
        out.push_str("</div>");
    }
}

fn render_shape(shape: Node<'_>, styles: &OdfStyles, out: &mut String) {
    let mut css = position_css(shape, styles);
    let base_para = inherited_frame_para_css(shape, styles);

    let vector_svg = render_odf_vector_svg(shape, styles);
    if vector_svg.is_some() {
        css.set("background-color", "transparent");
        css.set("border", "none");
        css.set("padding", "0");
    } else if shape.matches("ellipse") || shape.matches("circle") {
        css.set("border-radius", "50%");
    } else if shape.matches("rect")
        && let Some(r) = attr_local(shape, "corner-radius").and_then(length)
    {
        css.set("border-radius", Pt(r));
    }

    let mut text_html = String::new();
    render_text_nodes(shape, styles, &base_para, &mut text_html, 0, 1, None);

    let _ = write!(out, "<div class=\"shape\"{}>", css.attribute());
    if let Some(svg) = vector_svg {
        if text_html.is_empty() {
            out.push_str(&svg);
        } else {
            let _ = write!(
                out,
                "<div style=\"position:absolute;inset:0;\">{svg}</div><div style=\"position:relative;padding:3pt 5pt;\">{text_html}</div>"
            );
        }
    } else {
        out.push_str(&text_html);
    }
    out.push_str("</div>");
}

fn render_line(line: Node<'_>, styles: &OdfStyles, out: &mut String) {
    let x1 = attr_local(line, "x1").and_then(length).unwrap_or(0.0);
    let y1 = attr_local(line, "y1").and_then(length).unwrap_or(0.0);
    let x2 = attr_local(line, "x2").and_then(length).unwrap_or(0.0);
    let y2 = attr_local(line, "y2").and_then(length).unwrap_or(0.0);
    let min_x = x1.min(x2);
    let min_y = y1.min(y2);
    let w = (x1 - x2).abs().max(1.0);
    let h = (y1 - y2).abs().max(1.0);
    let (pres_style, draw_style, _) = odf_shape_style_names(line);
    let paint = styles.resolve_graphic_paint(pres_style, draw_style);
    let stroke = paint.stroke.as_deref().unwrap_or("#000000");
    let sw = paint.stroke_width;
    let dash_attr = if paint.stroke_dash {
        " stroke-dasharray=\"4 3\""
    } else {
        ""
    };
    let _ = write!(
        out,
        "<div class=\"shape\" style=\"left:{};top:{};width:{};height:{};padding:0;\"><svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {w:.1} {h:.1}\" width=\"100%\" height=\"100%\"><line x1=\"{:.1}\" y1=\"{:.1}\" x2=\"{:.1}\" y2=\"{:.1}\" stroke=\"{}\" stroke-width=\"{sw:.2}\"{dash_attr}/></svg></div>",
        Pt(min_x),
        Pt(min_y),
        Pt(w),
        Pt(h),
        x1 - min_x,
        y1 - min_y,
        x2 - min_x,
        y2 - min_y,
        escape_attribute(stroke)
    );
}

fn render_slide_table(table: Node<'_>, styles: &OdfStyles, base_para: &Css, out: &mut String) {
    out.push_str("<table class=\"odp-table\"><tbody>");
    for row in table
        .elements()
        .filter(|n| n.matches("table-row"))
        .take(MAX_ROWS)
    {
        out.push_str("<tr>");
        for cell in row.elements().take(MAX_COLS) {
            if cell.matches("covered-table-cell") {
                continue;
            }
            if !cell.matches("table-cell") {
                continue;
            }
            let css = styles.resolve_css(
                "table-cell",
                attr_local(cell, "style-name"),
                StylePart::Cell,
            );
            let colspan = attr_local(cell, "number-columns-spanned")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1)
                .clamp(1, MAX_COLS);
            let rowspan = attr_local(cell, "number-rows-spanned")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1)
                .clamp(1, MAX_ROWS);
            out.push_str("<td");
            if colspan > 1 {
                let _ = write!(out, " colspan=\"{colspan}\"");
            }
            if rowspan > 1 {
                let _ = write!(out, " rowspan=\"{rowspan}\"");
            }
            out.push_str(&css.attribute());
            out.push('>');
            render_text_nodes(cell, styles, base_para, out, 0, 1, None);
            out.push_str("</td>");
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table>");
}

fn render_text_nodes(
    parent: Node<'_>,
    styles: &OdfStyles,
    base_para: &Css,
    out: &mut String,
    depth: usize,
    list_level: usize,
    inherited_list_style: Option<&str>,
) {
    if depth > MAX_DEPTH {
        return;
    }
    for child in parent.elements() {
        match child.local_name() {
            "p" | "h" => {
                let mut css = base_para.clone();
                styles.apply_chain_into(
                    attr_local(child, "style-name"),
                    StylePart::Paragraph,
                    &mut css,
                );
                let _ = write!(out, "<p{}>", css.attribute());
                render_inlines(child, styles, out, depth + 1);
                out.push_str("</p>");
            }
            "list" => render_list_element(
                child,
                styles,
                base_para,
                out,
                depth + 1,
                list_level,
                inherited_list_style,
            ),
            _ => {}
        }
    }
}

fn render_list_element(
    list_node: Node<'_>,
    styles: &OdfStyles,
    base_para: &Css,
    out: &mut String,
    depth: usize,
    list_level: usize,
    inherited_list_style: Option<&str>,
) {
    if depth > MAX_DEPTH {
        return;
    }
    let list_style = attr_local(list_node, "style-name").or(inherited_list_style);
    let is_ordered = styles.is_ordered_list(list_style, list_level);
    let lvl_spec = styles.list_level(list_style, list_level);
    let tag = if is_ordered { "ol" } else { "ul" };

    let mut list_css = Css::default();
    if let Some(spec) = lvl_spec
        && !spec.has_custom_affix()
    {
        list_css.set("list-style-type", spec.css_list_type());
    }
    let start = lvl_spec.map_or(1, |s| s.start_value);

    let _ = write!(out, "<{tag}");
    if is_ordered && start != 1 {
        let _ = write!(out, " start=\"{start}\"");
    }
    out.push_str(&list_css.attribute());
    out.push('>');

    for item in list_node
        .elements()
        .filter(|n| n.matches("list-item") || n.matches("list-header"))
    {
        if item.matches("list-header") {
            out.push_str("<li style=\"list-style-type:none;\">");
        } else {
            out.push_str("<li>");
        }
        render_text_nodes(
            item,
            styles,
            base_para,
            out,
            depth + 1,
            list_level + 1,
            list_style,
        );
        out.push_str("</li>");
    }
    let _ = write!(out, "</{tag}>");
}

fn render_inlines(node: Node<'_>, styles: &OdfStyles, out: &mut String, depth: usize) {
    if depth > MAX_DEPTH {
        push_text(out, &text_without_annotations(node));
        return;
    }
    for child in node.children() {
        match child.kind() {
            NodeKind::Text | NodeKind::CData => {
                push_text(out, child.value().unwrap_or_default());
            }
            NodeKind::Element => match child.local_name() {
                "span" => {
                    let (mut css, pos) = styles.resolve_text_span(attr_local(child, "style-name"));
                    match pos {
                        TextPos::Super(scale) => {
                            if (scale - 0.75).abs() > 0.01 || !css.as_str().contains("font-size:") {
                                css.set("font-size", format!("{scale:.2}em"));
                            }
                            let _ = write!(out, "<sup{}>", css.attribute());
                            render_inlines(child, styles, out, depth + 1);
                            out.push_str("</sup>");
                        }
                        TextPos::Sub(scale) => {
                            if (scale - 0.75).abs() > 0.01 || !css.as_str().contains("font-size:") {
                                css.set("font-size", format!("{scale:.2}em"));
                            }
                            let _ = write!(out, "<sub{}>", css.attribute());
                            render_inlines(child, styles, out, depth + 1);
                            out.push_str("</sub>");
                        }
                        TextPos::Normal => {
                            let _ = write!(out, "<span{}>", css.attribute());
                            render_inlines(child, styles, out, depth + 1);
                            out.push_str("</span>");
                        }
                    }
                }
                "a" => {
                    let raw_href = attr_local(child, "href").unwrap_or("");
                    let rewritten;
                    let href = if let Some(fragment) = raw_href.strip_prefix('#') {
                        rewritten = format!("#{}", identifier("bm-", fragment));
                        rewritten.as_str()
                    } else {
                        raw_href
                    };
                    let _ = write!(out, "<a href=\"{}\">", escape_attribute(href));
                    render_inlines(child, styles, out, depth + 1);
                    out.push_str("</a>");
                }
                "bookmark" | "bookmark-start" => {
                    if let Some(name) = attr_local(child, "name") {
                        let id = identifier("bm-", name);
                        let _ = write!(out, "<a id=\"{}\"></a>", escape_attribute(&id));
                    }
                }
                "annotation" | "annotation-end" | "bookmark-end" | "tracked-changes" => {}
                "line-break" => out.push_str("<br/>"),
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
                _ => render_inlines(child, styles, out, depth + 1),
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use rupdf_core::CancelToken;
    use rupdf_display::{Event, PageOptions};

    use super::super::super::package::testing::zip;
    use super::*;

    fn test_options() -> OpenOptions {
        OpenOptions {
            fonts: Arc::new(rupdf_font::FontLibrary::bundled()),
            ..OpenOptions::default()
        }
    }

    #[test]
    fn odp_opens_slides_with_positioned_frames_and_notes() {
        let styles = br#"<office:document-styles xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
            xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0">
            <office:automatic-styles><style:page-layout style:name="PM1"><style:page-layout-properties fo:page-width="28cm" fo:page-height="21cm"/></style:page-layout></office:automatic-styles>
            <office:master-styles><style:master-page style:name="Default" style:page-layout-name="PM1"/></office:master-styles>
        </office:document-styles>"#;
        let content = br#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"
            xmlns:presentation="urn:oasis:names:tc:opendocument:xmlns:presentation:1.0"
            xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0"
            xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
            <office:body><office:presentation>
              <draw:page draw:name="Slide 1" draw:master-page-name="Default">
                <draw:frame presentation:class="title" svg:x="2cm" svg:y="1cm" svg:width="24cm" svg:height="3cm">
                  <draw:text-box><text:p>Welcome Deck</text:p></draw:text-box>
                </draw:frame>
                <presentation:notes>
                  <draw:frame presentation:class="notes"><draw:text-box><text:p>Talk slowly.</text:p></draw:text-box></draw:frame>
                </presentation:notes>
              </draw:page>
            </office:presentation></office:body>
        </office:document-content>"#;
        let file = zip(&[
            (
                "mimetype",
                b"application/vnd.oasis.opendocument.presentation",
            ),
            ("styles.xml", styles),
            ("content.xml", content),
        ]);
        let doc = open(file, &OpenOptions::default()).expect("opens ODP");
        assert_eq!(doc.format(), DocumentFormat::Odp);
        let outline = doc.outline();
        assert_eq!(outline.len(), 2);
        assert_eq!(outline[0].title, "Welcome Deck");
        assert_eq!(outline[1].title, "Slide Notes");
    }

    #[test]
    fn odp_frame_style_inheritance_ordered_lists_shapes_notes_and_hidden_slides() {
        let styles = br#"<office:document-styles xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
            xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0">
            <office:automatic-styles>
              <style:page-layout style:name="PM1"><style:page-layout-properties fo:page-width="400pt" fo:page-height="300pt"/></style:page-layout>
            </office:automatic-styles>
            <office:master-styles><style:master-page style:name="Default" style:page-layout-name="PM1"/></office:master-styles>
        </office:document-styles>"#;
        let content = br##"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
            xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"
            xmlns:presentation="urn:oasis:names:tc:opendocument:xmlns:presentation:1.0"
            xmlns:svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0"
            xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
            xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0">
            <office:automatic-styles>
              <style:style style:name="prTitle" style:family="presentation">
                <style:paragraph-properties fo:text-align="center"/>
                <style:text-properties fo:font-size="28pt" fo:color="#cc2244"/>
              </style:style>
              <style:style style:name="grShape" style:family="graphic">
                <style:graphic-properties draw:fill-color="#2288dd" draw:stroke="solid" svg:stroke-color="#113355"/>
              </style:style>
              <text:list-style style:name="LNum">
                <text:list-level-style-number text:level="1" style:num-format="1" text:start-value="3"/>
              </text:list-style>
              <text:list-style style:name="LBul">
                <text:list-level-style-bullet text:level="1" text:bullet-char="*"/>
              </text:list-style>
            </office:automatic-styles>
            <office:body><office:presentation>
              <draw:page draw:name="Visible" draw:master-page-name="Default">
                <draw:frame presentation:class="title" presentation:style-name="prTitle" svg:x="20pt" svg:y="10pt" svg:width="360pt" svg:height="50pt">
                  <draw:text-box><text:p>Styled Title</text:p></draw:text-box>
                </draw:frame>
                <draw:frame svg:x="20pt" svg:y="70pt" svg:width="180pt" svg:height="120pt">
                  <draw:text-box>
                    <text:list text:style-name="LNum">
                      <text:list-item><text:p>Third Item</text:p></text:list-item>
                    </text:list>
                    <text:list text:style-name="LBul">
                      <text:list-item><text:p>Bullet Item</text:p></text:list-item>
                    </text:list>
                  </draw:text-box>
                </draw:frame>
                <draw:custom-shape draw:style-name="grShape" svg:x="220pt" svg:y="80pt" svg:width="120pt" svg:height="80pt">
                  <text:p>Arrow</text:p>
                  <draw:enhanced-geometry svg:viewBox="0 0 100 100" draw:modifiers="60" draw:enhanced-path="M 0 25 L ?f0 25 L ?f0 0 L 100 50 L ?f0 100 L ?f0 75 L 0 75 Z">
                    <draw:equation draw:name="f0" draw:formula="$0"/>
                  </draw:enhanced-geometry>
                </draw:custom-shape>
                <draw:polygon draw:style-name="grShape" svg:x="220pt" svg:y="180pt" svg:width="80pt" svg:height="60pt" svg:viewBox="0 0 100 100" draw:points="0,100 50,0 100,100"/>
                <presentation:notes>
                  <draw:frame presentation:class="notes"><draw:text-box><text:p>Hidden Note</text:p></draw:text-box></draw:frame>
                </presentation:notes>
              </draw:page>
              <draw:page draw:name="SecretSlide" draw:master-page-name="Default" presentation:visibility="hidden">
                <draw:frame presentation:class="title" svg:x="20pt" svg:y="10pt" svg:width="300pt" svg:height="50pt">
                  <draw:text-box><text:p>Hidden Slide</text:p></draw:text-box>
                </draw:frame>
              </draw:page>
            </office:presentation></office:body>
        </office:document-content>"##;
        let file = zip(&[
            (
                "mimetype",
                b"application/vnd.oasis.opendocument.presentation",
            ),
            ("styles.xml", styles),
            ("content.xml", content),
        ]);

        // Omit notes + default exclude hidden slides -> exactly 1 page.
        let mut opts = test_options();
        opts.office.notes = NotesPlacement::Omit;
        let doc = open(Arc::clone(&file), &opts).expect("opens ODP");
        assert_eq!(doc.page_count(&CancelToken::new()).expect("page count"), 1);
        assert_eq!(doc.outline().len(), 1);

        let list = doc
            .display_list(0, &PageOptions::default())
            .expect("slide 0 display list");
        let mut has_title_style = false;
        let mut has_shape_path = false;
        let mut all_text = String::new();
        for event in list.events() {
            match event {
                Event::FillText { text, paint, .. } => {
                    for span in &text.spans {
                        all_text.push_str(span.text());
                        all_text.push(' ');
                        let font_size = span.matrix.a.hypot(span.matrix.b);
                        let is_crimson = paint.components.len() >= 3
                            && (paint.components[0] - (0xcc as f32 / 255.0)).abs() < 0.02
                            && (paint.components[1] - (0x22 as f32 / 255.0)).abs() < 0.02;
                        if span.text().contains("Styled")
                            && (font_size - 28.0).abs() < 0.5
                            && is_crimson
                        {
                            has_title_style = true;
                        }
                    }
                }
                Event::FillPath { .. } => {
                    has_shape_path = true;
                }
                _ => {}
            }
        }
        assert!(
            has_title_style,
            "frame presentation style did not cascade to text"
        );
        assert!(
            has_shape_path,
            "enhanced-geometry / polygon SVG path did not render"
        );
        assert!(
            all_text.contains("3."),
            "ordered list marker missing: {all_text}"
        );

        // With include_hidden = true -> 2 slides.
        opts.office.include_hidden = true;
        let doc_with_hidden = open(file, &opts).expect("opens ODP with hidden slide");
        assert_eq!(
            doc_with_hidden
                .page_count(&CancelToken::new())
                .expect("page count"),
            2
        );
    }
}
