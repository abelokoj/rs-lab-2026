//! `OpenDocument` Text (`ODT`, OASIS ODF 1.2 / 1.3).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_core::archive::normalize_name;
use rupdf_core::xml::{Node, NodeKind, escape_attribute};
use rupdf_display::{MetadataKey, PagedDocument};

use super::super::markup::{
    self, Css, Pt, address, font_family, identifier, length, push_text, squeeze,
};
use super::super::package::Package;
use super::{
    MAX_COLS, MAX_DEPTH, MAX_REPEATS, MAX_ROWS, attr_local, check_manifest_encryption, odf_metadata,
};
use crate::html::{Book, Chapter, HtmlSource, PageSizing, TocEntry};
use crate::{OpenOptions, ReflowError};

/// Most whitespace characters expanded by a single `<text:s text:c="..."/>`.
const MAX_SPACES: usize = 256;
/// Most inheritance hops when resolving `style:parent-style-name`.
const MAX_STYLE_CHAIN: usize = 32;

/// Base style sheet for `ODT` chapters.
const BASE_CSS: &str = "body { font-family: serif; font-size: 11pt; line-height: 1.25; margin: 0; }
p { margin: 0 0 6pt 0; }
h1, h2, h3, h4, h5, h6 { break-after: avoid; }
table { border-collapse: collapse; margin: 6pt 0; width: 100%; }
td, th { border: 0.5pt solid #aaa; padding: 3pt 5pt; vertical-align: top; }
img { max-width: 100%; }
div.textbox { border: 0.75pt solid #888; padding: 4pt 6pt; margin: 4pt 0; }
div.notes-section { border-top: 0.75pt solid #888; margin-top: 12pt; padding-top: 6pt; font-size: 9.5pt; }
a.note-ref { text-decoration: none; }";

/// Opens an `OpenDocument` text (`.odt`) file.
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] if `META-INF/manifest.xml` marks the package as encrypted,
/// or [`ReflowError::Corrupt`] if `content.xml` or its `office:text` body is missing.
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

    let text_body = content_root
        .child("body")
        .and_then(|b| b.child("text"))
        .ok_or(ReflowError::Corrupt("missing office:text in content.xml"))?;

    let metadata = odf_metadata(&package);
    let title = metadata
        .iter()
        .find(|(k, _)| *k == MetadataKey::Title)
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let language = metadata
        .iter()
        .find(|(k, _)| *k == MetadataKey::Language)
        .map(|(_, v)| v.as_str());

    let page_css = build_page_css(styles_doc.as_ref().and_then(|d| d.root()), &styles);
    let mut toc = Vec::new();
    let mut notes = Vec::new();
    let mut heading_id = 0_usize;

    let mut renderer = OdtRenderer {
        package: &package,
        styles: &styles,
        toc: &mut toc,
        notes: &mut notes,
        heading_id: &mut heading_id,
    };

    let mut body_html = String::new();
    for child in text_body.elements() {
        renderer.render_block(child, &mut body_html, 0);
    }

    if !notes.is_empty() {
        body_html.push_str("<div class=\"notes-section\"><h3>Notes</h3>");
        for note in &notes {
            let _ = write!(
                body_html,
                "<div id=\"{}\"><strong>[{}]</strong> {}</div>",
                escape_attribute(&note.id),
                escape_attribute(&note.label),
                note.body_html
            );
        }
        body_html.push_str("</div>");
    }

    let mut source = HtmlSource::xhtml(
        markup::document(title, language, "", &body_html),
        "text/content.xhtml",
    );
    source.css.push(BASE_CSS.to_owned());
    if !page_css.is_empty() {
        source.css.push(page_css);
    }
    source.page = PageSizing::Document;

    let mut builder = Book::builder(DocumentFormat::Odt)
        .chapter(Chapter::new(source))
        .resources(Arc::clone(&package.archive))
        .toc(toc);
    for (key, value) in metadata {
        builder = builder.metadata(key, value);
    }
    Ok(Arc::new(builder.build(options)))
}

// ---------------------------------------------------------------------------
// ODF Styles & Page Layout
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub(super) struct OdfStyle {
    pub(super) parent: Option<String>,
    pub(super) text_css: Vec<(String, String)>,
    pub(super) para_css: Vec<(String, String)>,
    pub(super) cell_css: Vec<(String, String)>,
    pub(super) col_width: Option<f32>,
    pub(super) row_height: Option<f32>,
    pub(super) graphic_css: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub(super) struct OdfPageLayout {
    pub(super) width: f32,
    pub(super) height: f32,
    pub(super) margin_top: f32,
    pub(super) margin_right: f32,
    pub(super) margin_bottom: f32,
    pub(super) margin_left: f32,
}

impl Default for OdfPageLayout {
    fn default() -> Self {
        Self {
            width: 595.28,
            height: 841.89,
            margin_top: 56.69,
            margin_right: 56.69,
            margin_bottom: 56.69,
            margin_left: 56.69,
        }
    }
}

#[derive(Debug, Clone)]
struct ListLevelKind {
    is_ordered: bool,
}

#[derive(Debug, Default)]
pub(super) struct OdfStyles {
    pub(super) by_name: HashMap<String, OdfStyle>,
    pub(super) defaults: HashMap<String, OdfStyle>,
    pub(super) page_layouts: HashMap<String, OdfPageLayout>,
    list_styles: HashMap<String, HashMap<usize, ListLevelKind>>,
}

impl OdfStyles {
    pub(super) fn load_root(&mut self, root: Node<'_>) {
        for container_name in ["styles", "automatic-styles"] {
            let Some(container) = root.child(container_name) else {
                continue;
            };
            for node in container.elements() {
                match node.local_name() {
                    "default-style" => {
                        if let Some(family) = attr_local(node, "family") {
                            self.defaults
                                .insert(family.to_owned(), parse_odf_style(node));
                        }
                    }
                    "style" => {
                        if let Some(name) = attr_local(node, "name") {
                            self.by_name.insert(name.to_owned(), parse_odf_style(node));
                        }
                    }
                    "page-layout" => {
                        if let Some(name) = attr_local(node, "name") {
                            self.page_layouts
                                .insert(name.to_owned(), parse_page_layout(node));
                        }
                    }
                    "list-style" => {
                        if let Some(name) = attr_local(node, "name") {
                            let mut levels = HashMap::new();
                            for lvl in node.elements() {
                                let Some(n) =
                                    attr_local(lvl, "level").and_then(|v| v.parse::<usize>().ok())
                                else {
                                    continue;
                                };
                                let is_ordered = lvl.matches("list-level-style-number");
                                levels.insert(n, ListLevelKind { is_ordered });
                            }
                            self.list_styles.insert(name.to_owned(), levels);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    pub(super) fn resolve_css(&self, family: &str, name: Option<&str>, kind: StylePart) -> Css {
        let mut css = Css::default();
        if let Some(def) = self.defaults.get(family) {
            apply_part(def, kind, &mut css);
        }
        let Some(start) = name else {
            return css;
        };
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut cursor = Some(start);
        for _ in 0..MAX_STYLE_CHAIN {
            let Some(id) = cursor else {
                break;
            };
            if !seen.insert(id) {
                break;
            }
            let Some(style) = self.by_name.get(id) else {
                break;
            };
            chain.push(style);
            cursor = style.parent.as_deref();
        }
        for style in chain.into_iter().rev() {
            apply_part(style, kind, &mut css);
        }
        css
    }

    pub(super) fn column_width(&self, name: &str) -> Option<f32> {
        self.by_name.get(name)?.col_width
    }

    pub(super) fn row_height(&self, name: &str) -> Option<f32> {
        self.by_name.get(name)?.row_height
    }

    fn is_ordered_list(&self, name: Option<&str>, level: usize) -> bool {
        let Some(name) = name else {
            return false;
        };
        self.list_styles
            .get(name)
            .and_then(|m| m.get(&level).or_else(|| m.get(&1)))
            .is_some_and(|k| k.is_ordered)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum StylePart {
    Text,
    Paragraph,
    Cell,
    Graphic,
}

fn apply_part(style: &OdfStyle, part: StylePart, css: &mut Css) {
    let entries = match part {
        StylePart::Text => &style.text_css,
        StylePart::Paragraph => {
            for (k, v) in &style.para_css {
                css.set(k, v);
            }
            &style.text_css
        }
        StylePart::Cell => {
            for (k, v) in &style.cell_css {
                css.set(k, v);
            }
            &style.text_css
        }
        StylePart::Graphic => &style.graphic_css,
    };
    for (k, v) in entries {
        css.set(k, v);
    }
}

fn parse_odf_style(node: Node<'_>) -> OdfStyle {
    let mut style = OdfStyle {
        parent: attr_local(node, "parent-style-name").map(str::to_owned),
        ..OdfStyle::default()
    };

    if let Some(tp) = node.child("text-properties") {
        if let Some(f) = attr_local(tp, "font-family").or_else(|| attr_local(tp, "font-name")) {
            style
                .text_css
                .push(("font-family".to_owned(), font_family(f)));
        }
        if let Some(sz) = attr_local(tp, "font-size").and_then(length) {
            style
                .text_css
                .push(("font-size".to_owned(), Pt(sz).to_string()));
        }
        if let Some(w) = attr_local(tp, "font-weight") {
            style
                .text_css
                .push(("font-weight".to_owned(), w.to_owned()));
        }
        if let Some(s) = attr_local(tp, "font-style") {
            style.text_css.push(("font-style".to_owned(), s.to_owned()));
        }
        if let Some(c) = attr_local(tp, "color") {
            style.text_css.push(("color".to_owned(), c.to_owned()));
        }
        if let Some(bg) = attr_local(tp, "background-color").filter(|v| *v != "transparent") {
            style
                .text_css
                .push(("background-color".to_owned(), bg.to_owned()));
        }
        let underline = attr_local(tp, "text-underline-style").is_some_and(|v| v != "none");
        let strike = attr_local(tp, "text-line-through-style").is_some_and(|v| v != "none");
        match (underline, strike) {
            (true, true) => style.text_css.push((
                "text-decoration-line".to_owned(),
                "underline line-through".to_owned(),
            )),
            (true, false) => style
                .text_css
                .push(("text-decoration-line".to_owned(), "underline".to_owned())),
            (false, true) => style
                .text_css
                .push(("text-decoration-line".to_owned(), "line-through".to_owned())),
            (false, false) => {}
        }
        if let Some(pos) = attr_local(tp, "text-position") {
            if pos.starts_with("super") {
                style
                    .text_css
                    .push(("vertical-align".to_owned(), "super".to_owned()));
                style
                    .text_css
                    .push(("font-size".to_owned(), "0.75em".to_owned()));
            } else if pos.starts_with("sub") {
                style
                    .text_css
                    .push(("vertical-align".to_owned(), "sub".to_owned()));
                style
                    .text_css
                    .push(("font-size".to_owned(), "0.75em".to_owned()));
            }
        }
    }

    if let Some(pp) = node.child("paragraph-properties") {
        if let Some(align) = attr_local(pp, "text-align") {
            let mapped = match align {
                "start" => "left",
                "end" => "right",
                other => other,
            };
            style
                .para_css
                .push(("text-align".to_owned(), mapped.to_owned()));
        }
        for (odf, css_prop) in [
            ("margin-top", "margin-top"),
            ("margin-bottom", "margin-bottom"),
            ("margin-left", "margin-left"),
            ("margin-right", "margin-right"),
            ("text-indent", "text-indent"),
        ] {
            if let Some(pt) = attr_local(pp, odf).and_then(length) {
                style
                    .para_css
                    .push((css_prop.to_owned(), Pt(pt).to_string()));
            }
        }
        if let Some(bg) = attr_local(pp, "background-color").filter(|v| *v != "transparent") {
            style
                .para_css
                .push(("background-color".to_owned(), bg.to_owned()));
        }
        if attr_local(pp, "break-before") == Some("page") {
            style
                .para_css
                .push(("break-before".to_owned(), "page".to_owned()));
        }
        if attr_local(pp, "keep-with-next") == Some("always") {
            style
                .para_css
                .push(("break-after".to_owned(), "avoid".to_owned()));
        }
        if attr_local(pp, "writing-mode").is_some_and(|m| m.starts_with("rl")) {
            style
                .para_css
                .push(("direction".to_owned(), "rtl".to_owned()));
        }
    }

    if let Some(cp) = node.child("table-cell-properties") {
        if let Some(bg) = attr_local(cp, "background-color").filter(|v| *v != "transparent") {
            style
                .cell_css
                .push(("background-color".to_owned(), bg.to_owned()));
        }
        for side in [
            "border",
            "border-top",
            "border-bottom",
            "border-left",
            "border-right",
        ] {
            if let Some(b) = attr_local(cp, side) {
                style.cell_css.push((side.to_owned(), b.to_owned()));
            }
        }
        if let Some(va) = attr_local(cp, "vertical-align") {
            let mapped = match va {
                "middle" => "middle",
                "bottom" => "bottom",
                _ => "top",
            };
            style
                .cell_css
                .push(("vertical-align".to_owned(), mapped.to_owned()));
        }
        if attr_local(cp, "wrap-option") == Some("wrap") {
            style
                .cell_css
                .push(("white-space".to_owned(), "pre-wrap".to_owned()));
        }
    }

    if let Some(colp) = node.child("table-column-properties") {
        style.col_width = attr_local(colp, "column-width").and_then(length);
    }
    if let Some(rowp) = node.child("table-row-properties") {
        style.row_height = attr_local(rowp, "row-height")
            .or_else(|| attr_local(rowp, "min-row-height"))
            .and_then(length);
    }

    if let Some(gp) = node.child("graphic-properties") {
        if attr_local(gp, "fill") != Some("none")
            && let Some(c) = attr_local(gp, "fill-color")
        {
            style
                .graphic_css
                .push(("background-color".to_owned(), c.to_owned()));
        }
        if attr_local(gp, "stroke") != Some("none")
            && let Some(c) = attr_local(gp, "stroke-color")
        {
            let w = attr_local(gp, "stroke-width")
                .and_then(length)
                .unwrap_or(0.75)
                .clamp(0.5, 12.0);
            style
                .graphic_css
                .push(("border".to_owned(), format!("{} solid {c}", Pt(w))));
        }
    }

    style
}

fn parse_page_layout(node: Node<'_>) -> OdfPageLayout {
    let mut layout = OdfPageLayout::default();
    let Some(pr) = node.child("page-layout-properties") else {
        return layout;
    };
    if let Some(w) = attr_local(pr, "page-width").and_then(length) {
        layout.width = w.clamp(72.0, 14_400.0);
    }
    if let Some(h) = attr_local(pr, "page-height").and_then(length) {
        layout.height = h.clamp(72.0, 14_400.0);
    }
    if let Some(m) = attr_local(pr, "margin").and_then(length) {
        layout.margin_top = m;
        layout.margin_right = m;
        layout.margin_bottom = m;
        layout.margin_left = m;
    }
    if let Some(v) = attr_local(pr, "margin-top").and_then(length) {
        layout.margin_top = v;
    }
    if let Some(v) = attr_local(pr, "margin-right").and_then(length) {
        layout.margin_right = v;
    }
    if let Some(v) = attr_local(pr, "margin-bottom").and_then(length) {
        layout.margin_bottom = v;
    }
    if let Some(v) = attr_local(pr, "margin-left").and_then(length) {
        layout.margin_left = v;
    }
    layout
}

fn build_page_css(styles_root: Option<Node<'_>>, styles: &OdfStyles) -> String {
    let master = styles_root
        .and_then(|r| r.child("master-styles"))
        .and_then(|m| m.child("master-page"));
    let layout = master
        .and_then(|m| attr_local(m, "page-layout-name"))
        .and_then(|name| styles.page_layouts.get(name))
        .or_else(|| styles.page_layouts.values().next())
        .cloned()
        .unwrap_or_default();

    let mut css = format!(
        "@page {{ size: {} {}; margin: {} {} {} {};",
        Pt(layout.width),
        Pt(layout.height),
        Pt(layout.margin_top),
        Pt(layout.margin_right),
        Pt(layout.margin_bottom),
        Pt(layout.margin_left)
    );
    if let Some(mp) = master {
        if let Some(hdr) = mp.child("header") {
            let text = squeeze(&hdr.text());
            if !text.is_empty() {
                let esc = text.replace('\\', "\\\\").replace('"', "\\\"");
                let _ = write!(
                    css,
                    " @top-center {{ content: \"{esc}\"; font-size: 9pt; }}"
                );
            }
        }
        if let Some(ftr) = mp.child("footer") {
            let text = squeeze(&ftr.text());
            if !text.is_empty() {
                let esc = text.replace('\\', "\\\\").replace('"', "\\\"");
                let _ = write!(
                    css,
                    " @bottom-center {{ content: \"{esc}\"; font-size: 9pt; }}"
                );
            }
        }
    }
    css.push_str(" }");
    css
}

// ---------------------------------------------------------------------------
// Body Rendering
// ---------------------------------------------------------------------------

struct OdtNote {
    id: String,
    label: String,
    body_html: String,
}

struct OdtRenderer<'a> {
    package: &'a Package,
    styles: &'a OdfStyles,
    toc: &'a mut Vec<TocEntry>,
    notes: &'a mut Vec<OdtNote>,
    heading_id: &'a mut usize,
}

impl OdtRenderer<'_> {
    fn render_block(&mut self, node: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        match node.local_name() {
            "h" => self.render_heading(node, out, depth),
            "p" => self.render_paragraph(node, out, depth),
            "list" => self.render_list(node, out, depth, 1, None),
            "table" => self.render_table(node, out, depth),
            "section" => {
                for child in node.elements() {
                    self.render_block(child, out, depth + 1);
                }
            }
            "table-of-content" | "alphabetical-index" | "illustration-index" => {
                if let Some(body) = node.child("index-body") {
                    for child in body.elements() {
                        self.render_block(child, out, depth + 1);
                    }
                }
            }
            "tracked-changes" | "sequence-decls" | "user-field-decls" | "variable-decls" => {}
            _ => {}
        }
    }

    fn render_heading(&mut self, node: Node<'_>, out: &mut String, depth: usize) {
        let level = attr_local(node, "outline-level")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, 6);
        let css = self.styles.resolve_css(
            "paragraph",
            attr_local(node, "style-name"),
            StylePart::Paragraph,
        );
        *self.heading_id += 1;
        let id = format!("hdg_{}", *self.heading_id);
        let title = squeeze(&node.text());
        if !title.is_empty() && depth == 0 {
            self.toc
                .push(TocEntry::new(title, format!("/text/content.xhtml#{id}")));
        }
        let _ = write!(out, "<h{level} id=\"{id}\"{}>", css.attribute());
        self.render_inlines(node, out, depth + 1);
        let _ = write!(out, "</h{level}>");
    }

    fn render_paragraph(&mut self, node: Node<'_>, out: &mut String, depth: usize) {
        let css = self.styles.resolve_css(
            "paragraph",
            attr_local(node, "style-name"),
            StylePart::Paragraph,
        );
        let _ = write!(out, "<p{}>", css.attribute());
        let before = out.len();
        self.render_inlines(node, out, depth + 1);
        if out.len() == before {
            out.push_str("&#160;");
        }
        out.push_str("</p>");
    }

    fn render_list(
        &mut self,
        node: Node<'_>,
        out: &mut String,
        depth: usize,
        level: usize,
        inherited_style: Option<&str>,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        let style_name = attr_local(node, "style-name").or(inherited_style);
        let tag = if self.styles.is_ordered_list(style_name, level) {
            "ol"
        } else {
            "ul"
        };
        let _ = write!(out, "<{tag}>");
        for item in node
            .elements()
            .filter(|n| n.matches("list-item") || n.matches("list-header"))
        {
            out.push_str("<li>");
            for child in item.elements() {
                if child.matches("list") {
                    self.render_list(child, out, depth + 1, level + 1, style_name);
                } else {
                    self.render_block(child, out, depth + 1);
                }
            }
            out.push_str("</li>");
        }
        let _ = write!(out, "</{tag}>");
    }

    fn render_table(&mut self, table: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let mut col_widths: Vec<Option<f32>> = Vec::new();
        for col in table.elements().filter(|n| n.matches("table-column")) {
            let repeat = attr_local(col, "number-columns-repeated")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1)
                .min(MAX_COLS.saturating_sub(col_widths.len()));
            let width = attr_local(col, "style-name").and_then(|n| self.styles.column_width(n));
            for _ in 0..repeat {
                col_widths.push(width);
            }
        }

        out.push_str("<table>");
        if col_widths.iter().any(Option::is_some) {
            out.push_str("<colgroup>");
            for w in &col_widths {
                match w {
                    Some(pt) => {
                        let _ = write!(out, "<col style=\"width:{};\"/>", Pt(*pt));
                    }
                    None => out.push_str("<col/>"),
                }
            }
            out.push_str("</colgroup>");
        }

        let mut rows_done = 0_usize;
        for child in table.elements() {
            if rows_done >= MAX_ROWS {
                break;
            }
            if child.matches("table-header-rows") {
                out.push_str("<thead>");
                for row in child.elements().filter(|n| n.matches("table-row")) {
                    self.render_table_row(row, true, out, depth + 1, &mut rows_done);
                }
                out.push_str("</thead>");
            } else if child.matches("table-row") {
                self.render_table_row(child, false, out, depth + 1, &mut rows_done);
            } else if child.matches("table-rows") {
                out.push_str("<tbody>");
                for row in child.elements().filter(|n| n.matches("table-row")) {
                    self.render_table_row(row, false, out, depth + 1, &mut rows_done);
                }
                out.push_str("</tbody>");
            }
        }
        out.push_str("</table>");
    }

    fn render_table_row(
        &mut self,
        row: Node<'_>,
        is_header: bool,
        out: &mut String,
        depth: usize,
        rows_done: &mut usize,
    ) {
        if *rows_done >= MAX_ROWS {
            return;
        }
        let repeat = attr_local(row, "number-rows-repeated")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1)
            .min(MAX_REPEATS)
            .min(MAX_ROWS - *rows_done);
        let cell_tag = if is_header { "th" } else { "td" };
        let row_h = attr_local(row, "style-name").and_then(|n| self.styles.row_height(n));

        for _ in 0..repeat {
            *rows_done += 1;
            if let Some(h) = row_h {
                let _ = write!(out, "<tr style=\"height:{};\">", Pt(h));
            } else {
                out.push_str("<tr>");
            }
            let mut cols_done = 0_usize;
            for cell in row.elements() {
                if cols_done >= MAX_COLS {
                    break;
                }
                if cell.matches("covered-table-cell") {
                    cols_done += 1;
                    continue;
                }
                if !cell.matches("table-cell") {
                    continue;
                }
                let cell_rep = attr_local(cell, "number-columns-repeated")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .min(MAX_COLS - cols_done);
                let colspan = attr_local(cell, "number-columns-spanned")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, MAX_COLS);
                let rowspan = attr_local(cell, "number-rows-spanned")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, MAX_ROWS);
                let css = self.styles.resolve_css(
                    "table-cell",
                    attr_local(cell, "style-name"),
                    StylePart::Cell,
                );
                let mut cell_inner = String::new();
                for sub in cell.elements() {
                    self.render_block(sub, &mut cell_inner, depth + 1);
                }
                for _ in 0..cell_rep {
                    cols_done += colspan;
                    let _ = write!(out, "<{cell_tag}");
                    if colspan > 1 {
                        let _ = write!(out, " colspan=\"{colspan}\"");
                    }
                    if rowspan > 1 {
                        let _ = write!(out, " rowspan=\"{rowspan}\"");
                    }
                    out.push_str(&css.attribute());
                    out.push('>');
                    out.push_str(&cell_inner);
                    let _ = write!(out, "</{cell_tag}>");
                }
            }
            out.push_str("</tr>");
        }
    }

    fn render_inlines(&mut self, node: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            push_text(out, &node.text());
            return;
        }
        for child in node.children() {
            match child.kind() {
                NodeKind::Text | NodeKind::CData => {
                    push_text(out, child.value().unwrap_or_default());
                }
                NodeKind::Element => self.render_inline(child, out, depth + 1),
                _ => {}
            }
        }
    }

    fn render_inline(&mut self, node: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        match node.local_name() {
            "span" => {
                let css = self.styles.resolve_css(
                    "text",
                    attr_local(node, "style-name"),
                    StylePart::Text,
                );
                if css.is_empty() {
                    self.render_inlines(node, out, depth);
                } else {
                    let _ = write!(out, "<span{}>", css.attribute());
                    self.render_inlines(node, out, depth);
                    out.push_str("</span>");
                }
            }
            "a" => {
                let href = attr_local(node, "href").unwrap_or("");
                let _ = write!(out, "<a href=\"{}\">", escape_attribute(href));
                self.render_inlines(node, out, depth);
                out.push_str("</a>");
            }
            "s" => {
                let count = attr_local(node, "c")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .min(MAX_SPACES);
                for _ in 0..count {
                    out.push_str("&#160;");
                }
            }
            "tab" => out.push_str("&#160;&#160;&#160;&#160;"),
            "line-break" => out.push_str("<br/>"),
            "bookmark" | "bookmark-start" => {
                if let Some(name) = attr_local(node, "name") {
                    let _ = write!(
                        out,
                        "<a id=\"{}\"></a>",
                        escape_attribute(&identifier("bm-", name))
                    );
                }
            }
            "note" => {
                let num = self.notes.len() + 1;
                let label = node
                    .child("note-citation")
                    .map(|n| squeeze(&n.text()))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| num.to_string());
                let id = format!("odt-note-{num}");
                let mut note_html = String::new();
                if let Some(body) = node.child("note-body") {
                    for child in body.elements() {
                        self.render_block(child, &mut note_html, depth + 1);
                    }
                }
                let _ = write!(
                    out,
                    "<sup><a class=\"note-ref\" href=\"#{id}\">{}</a></sup>",
                    escape_attribute(&label)
                );
                self.notes.push(OdtNote {
                    id,
                    label,
                    body_html: note_html,
                });
            }
            "frame" => self.render_frame(node, out, depth + 1),
            _ => self.render_inlines(node, out, depth),
        }
    }

    fn render_frame(&mut self, frame: Node<'_>, out: &mut String, depth: usize) {
        let mut css = Css::default();
        if let Some(w) = attr_local(frame, "width").and_then(length) {
            css.set("width", Pt(w));
        }
        if let Some(h) = attr_local(frame, "height").and_then(length) {
            css.set("height", Pt(h));
        }

        if let Some(img) = frame.child("image")
            && let Some(href) = attr_local(img, "href")
        {
            let path = normalize_name(href);
            if self.package.archive.contains(&path) {
                let _ = write!(
                    out,
                    "<img src=\"{}\" alt=\"\"{}/>",
                    escape_attribute(&address(&path)),
                    css.attribute()
                );
                return;
            }
        }
        if let Some(obj) = frame.child("object")
            && let Some(href) = attr_local(obj, "href")
        {
            let math_path = normalize_name(&format!("{}/content.xml", href.trim_end_matches('/')));
            if let Some(math_doc) = self.package.xml(&math_path)
                && let Some(root) = math_doc.root()
                && root.matches("math")
            {
                out.push_str(&root.to_xml());
                return;
            }
        }
        if let Some(tb) = frame.child("text-box") {
            let _ = write!(out, "<div class=\"textbox\"{}>", css.attribute());
            for child in tb.elements() {
                self.render_block(child, out, depth + 1);
            }
            out.push_str("</div>");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::package::testing::zip;
    use super::*;

    #[test]
    fn odt_opens_headings_lists_tables_and_notes() {
        let meta = br#"<office:document-meta xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:dc="http://purl.org/dc/elements/1.1/">
            <office:meta><dc:title>Memo</dc:title><dc:creator>Lin</dc:creator></office:meta>
        </office:document-meta>"#;
        let styles = br#"<office:document-styles xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
            xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0">
            <office:styles><style:style style:name="Emph" style:family="text"><style:text-properties fo:font-weight="bold"/></style:style></office:styles>
        </office:document-styles>"#;
        let content = br#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
            xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
            xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0">
            <office:body><office:text>
              <text:h text:outline-level="1">Overview</text:h>
              <text:p>Hello <text:span text:style-name="Emph">world</text:span><text:note><text:note-citation>1</text:note-citation><text:note-body><text:p>Footnote</text:p></text:note-body></text:note></text:p>
              <table:table><table:table-row><table:table-cell table:number-columns-spanned="2"><text:p>Span</text:p></table:table-cell><table:covered-table-cell/></table:table-row></table:table>
            </office:text></office:body>
        </office:document-content>"#;
        let file = zip(&[
            ("mimetype", b"application/vnd.oasis.opendocument.text"),
            ("meta.xml", meta),
            ("styles.xml", styles),
            ("content.xml", content),
        ]);
        let doc = open(file, &OpenOptions::default()).expect("opens ODT");
        assert_eq!(doc.format(), DocumentFormat::Odt);
        assert_eq!(doc.metadata(MetadataKey::Title).as_deref(), Some("Memo"));
        assert_eq!(doc.outline()[0].title, "Overview");
    }

    #[test]
    fn encrypted_odt_is_refused() {
        let manifest = br#"<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0">
            <manifest:file-entry manifest:full-path="content.xml"><manifest:encryption-data/></manifest:file-entry>
        </manifest:manifest>"#;
        let file = zip(&[("META-INF/manifest.xml", manifest), ("content.xml", b"enc")]);
        assert!(matches!(
            open(file, &OpenOptions::default()),
            Err(ReflowError::Encrypted)
        ));
    }
}
