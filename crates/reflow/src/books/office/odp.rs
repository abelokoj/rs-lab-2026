//! `OpenDocument` Presentation (`ODP`, OASIS ODF 1.2 / 1.3).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_core::archive::normalize_name;
use rupdf_core::xml::{Node, NodeKind, escape_attribute};
use rupdf_display::{MetadataKey, PagedDocument};

use super::super::markup::{self, Css, Pt, address, length, push_text, squeeze};
use super::super::package::Package;
use super::odt::{OdfPageLayout, OdfStyles, StylePart};
use super::{
    MAX_COLS, MAX_DEPTH, MAX_ROWS, MAX_SHAPES, MAX_SLIDES, NotesPlacement, attr_local,
    check_manifest_encryption, odf_metadata,
};
use crate::html::{Book, Chapter, HtmlSource, PageSizing, TocEntry};
use crate::{OpenOptions, ReflowError};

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

/// Opens an `OpenDocument` presentation (`.odp`) with default settings.
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] if `META-INF/manifest.xml` marks the package as encrypted,
/// or [`ReflowError::Corrupt`] if `content.xml` or its `office:presentation` body is missing.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    open_with(data, &OdpOptions::default(), options)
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

    for (idx, page) in pres
        .elements()
        .filter(|n| n.matches("page"))
        .take(MAX_SLIDES)
        .enumerate()
    {
        let slide_num = idx + 1;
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
                    push_text(&mut nh, &format!("Notes — {label}"));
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
        for (slide_num, label, text) in collected_notes {
            nh.push_str("<h3>");
            push_text(&mut nh, &format!("Slide {slide_num}: {label}"));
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
            let text = squeeze(&frame.text());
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
                let text = squeeze(&p.text());
                if !text.is_empty() {
                    lines.push(text);
                }
            }
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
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
            "custom-shape" | "rect" | "ellipse" | "circle" => {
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

fn position_css(node: Node<'_>, styles: &OdfStyles) -> Css {
    let mut css = styles.resolve_css(
        "graphic",
        attr_local(node, "style-name"),
        StylePart::Graphic,
    );
    if let Some(x) = attr_local(node, "x").and_then(length) {
        css.set("left", Pt(x));
    }
    if let Some(y) = attr_local(node, "y").and_then(length) {
        css.set("top", Pt(y));
    }
    if let Some(w) = attr_local(node, "width").and_then(length) {
        css.set("width", Pt(w));
    }
    if let Some(h) = attr_local(node, "height").and_then(length) {
        css.set("height", Pt(h));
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
        render_slide_table(tbl, styles, out);
        out.push_str("</div>");
        return;
    }
    if let Some(tb) = frame.child("text-box") {
        let _ = write!(out, "<div class=\"shape\"{}>", css.attribute());
        render_text_nodes(tb, styles, out, depth + 1);
        out.push_str("</div>");
    }
}

fn render_shape(shape: Node<'_>, styles: &OdfStyles, out: &mut String) {
    let mut css = position_css(shape, styles);
    if shape.matches("ellipse") || shape.matches("circle") {
        css.set("border-radius", "50%");
    }
    let _ = write!(out, "<div class=\"shape\"{}>", css.attribute());
    render_text_nodes(shape, styles, out, 0);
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
    let graphic_css = styles.resolve_css(
        "graphic",
        attr_local(line, "style-name"),
        StylePart::Graphic,
    );
    let stroke = graphic_css
        .as_str()
        .split(';')
        .find_map(|decl| decl.strip_prefix("border:"))
        .and_then(|val| val.split_whitespace().last())
        .unwrap_or("#000000");
    let _ = write!(
        out,
        "<div class=\"shape\" style=\"left:{};top:{};width:{};height:{};padding:0;\"><svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {w:.1} {h:.1}\" width=\"100%\" height=\"100%\"><line x1=\"{:.1}\" y1=\"{:.1}\" x2=\"{:.1}\" y2=\"{:.1}\" stroke=\"{}\" stroke-width=\"1\"/></svg></div>",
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

fn render_slide_table(table: Node<'_>, styles: &OdfStyles, out: &mut String) {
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
            render_text_nodes(cell, styles, out, 0);
            out.push_str("</td>");
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table>");
}

fn render_text_nodes(parent: Node<'_>, styles: &OdfStyles, out: &mut String, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    for child in parent.elements() {
        match child.local_name() {
            "p" | "h" => {
                let css = styles.resolve_css(
                    "paragraph",
                    attr_local(child, "style-name"),
                    StylePart::Paragraph,
                );
                let _ = write!(out, "<p{}>", css.attribute());
                render_inlines(child, styles, out, depth + 1);
                out.push_str("</p>");
            }
            "list" => {
                out.push_str("<ul>");
                for item in child.elements().filter(|n| n.matches("list-item")) {
                    out.push_str("<li>");
                    render_text_nodes(item, styles, out, depth + 1);
                    out.push_str("</li>");
                }
                out.push_str("</ul>");
            }
            _ => {}
        }
    }
}

fn render_inlines(node: Node<'_>, styles: &OdfStyles, out: &mut String, depth: usize) {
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
                "span" => {
                    let css = styles.resolve_css(
                        "text",
                        attr_local(child, "style-name"),
                        StylePart::Text,
                    );
                    let _ = write!(out, "<span{}>", css.attribute());
                    render_inlines(child, styles, out, depth + 1);
                    out.push_str("</span>");
                }
                "a" => {
                    let href = attr_local(child, "href").unwrap_or("");
                    let _ = write!(out, "<a href=\"{}\">", escape_attribute(href));
                    render_inlines(child, styles, out, depth + 1);
                    out.push_str("</a>");
                }
                "line-break" => out.push_str("<br/>"),
                "tab" => out.push_str("&#160;&#160;&#160;&#160;"),
                "s" => out.push_str("&#160;"),
                _ => render_inlines(child, styles, out, depth + 1),
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::package::testing::zip;
    use super::*;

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
}
