//! Microsoft Word (`DOCX`, `ECMA-376` `WordprocessingML`).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_core::xml::{Document, Node, escape_attribute};
use rupdf_display::{MetadataKey, PagedDocument};

use super::super::markup::{self, Css, Pt, address, font_family, identifier, push_text, squeeze};
use super::super::math::omml_to_mathml;
use super::super::package::{Package, Relationships, related};
use super::{
    MAX_DEPTH, Theme, alpha_label, apply_shade, apply_tint, attr_local, emu_to_pt, format_rgb,
    half_pt, ooxml_metadata, parse_hex_rgb, roman, twips_to_pt,
};
use crate::html::{Book, Chapter, HtmlSource, PageSizing, TocEntry};
use crate::{OpenOptions, ReflowError};

/// Most paragraphs or table cells processed in one section before stopping.
const MAX_BLOCKS: usize = 500_000;
/// Most inheritance hops when resolving `w:basedOn`.
const MAX_STYLE_CHAIN: usize = 32;

/// How tracked changes (`w:ins` and `w:del`) are handled when reading a `DOCX` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TrackedChanges {
    /// Show insertions as normal text and omit deletions (Word's default print view).
    #[default]
    Accept,
    /// Omit insertions and keep deleted text.
    Reject,
    /// Render insertions as `<ins>` and deletions as `<del>`.
    Show,
}

/// Settings specific to opening a `DOCX` document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub struct DocxOptions {
    /// How tracked changes are displayed.
    pub tracked_changes: TrackedChanges,
}

/// Base style sheet for `DOCX` chapters.
const BASE_CSS: &str = "body { font-family: \"Calibri\", sans-serif; font-size: 11pt; line-height: 1.15; margin: 0; }
p { margin: 0 0 6pt 0; }
h1, h2, h3, h4, h5, h6 { break-after: avoid; }
table { border-collapse: collapse; margin: 4pt 0; }
td, th { vertical-align: top; padding: 2pt 4pt; }
img { max-width: 100%; }
div.textbox { border: 0.75pt solid #888; padding: 4pt 6pt; margin: 4pt 0; background-color: #fff; }
ins.tracked { color: #0a6640; text-decoration: underline; }
del.tracked { color: #b00020; text-decoration: line-through; }
span.comment-ref { font-size: 0.75em; vertical-align: super; color: #7a5200; }
a.note-ref { text-decoration: none; }
div.notes-section { border-top: 0.75pt solid #888; margin-top: 12pt; padding-top: 6pt; font-size: 9.5pt; }";

/// Opens a `DOCX` document with default settings (tracked changes accepted).
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] for password-protected packages,
/// [`ReflowError::Unsupported`] for pre-2007 binary `.doc` files, or
/// [`ReflowError::Corrupt`] if `word/document.xml` is missing or unreadable.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    open_with(data, &DocxOptions::default(), options)
}

/// Opens a `DOCX` document with explicit [`DocxOptions`].
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] for password-protected packages,
/// [`ReflowError::Unsupported`] for pre-2007 binary `.doc` files, or
/// [`ReflowError::Corrupt`] if `word/document.xml` is missing or unreadable.
pub fn open_with(
    data: Arc<[u8]>,
    docx_options: &DocxOptions,
    options: &OpenOptions,
) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let package = Package::open(data, options)?;
    let root_rels = package.relationships("");
    let doc_path = related(&root_rels, "officeDocument")
        .unwrap_or("word/document.xml")
        .to_owned();
    let doc_xml = package
        .xml(&doc_path)
        .ok_or(ReflowError::Corrupt("missing word/document.xml"))?;
    let body = doc_xml
        .root()
        .and_then(|root| root.child("body"))
        .ok_or(ReflowError::Corrupt("missing w:body in document.xml"))?;

    let rels = package.relationships(&doc_path);
    let theme_path = related(&rels, "theme").unwrap_or("word/theme/theme1.xml");
    let theme = Theme::read(&package, theme_path);

    let styles_path = related(&rels, "styles").unwrap_or("word/styles.xml");
    let styles = Styles::read(&package, styles_path, &theme);

    let numbering_path = related(&rels, "numbering").unwrap_or("word/numbering.xml");
    let numbering = Numbering::read(&package, numbering_path);

    let footnotes = read_notes(&package, related(&rels, "footnotes"), "footnote");
    let endnotes = read_notes(&package, related(&rels, "endnotes"), "endnote");
    let comments = read_notes(&package, related(&rels, "comments"), "comment");

    let metadata = ooxml_metadata(&package);
    let title = metadata
        .iter()
        .find(|(k, _)| *k == MetadataKey::Title)
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let language = metadata
        .iter()
        .find(|(k, _)| *k == MetadataKey::Language)
        .map(|(_, v)| v.as_str());

    // Split body elements into sections at paragraph-level `w:sectPr`, ending with `body/w:sectPr`.
    let body_sect = body.child("sectPr");
    let mut sections: Vec<(Vec<Node<'_>>, Option<Node<'_>>)> = Vec::new();
    let mut current: Vec<Node<'_>> = Vec::new();
    for child in body.elements() {
        if child.matches("sectPr") {
            continue;
        }
        let para_sect = if child.matches("p") {
            child.child("pPr").and_then(|p| p.child("sectPr"))
        } else {
            None
        };
        current.push(child);
        if let Some(sect) = para_sect {
            sections.push((std::mem::take(&mut current), Some(sect)));
        }
    }
    if !current.is_empty() || sections.is_empty() {
        sections.push((current, body_sect));
    }

    // Collect bookmark names -> section path so cross-section internal links work.
    let mut bookmarks: HashMap<String, String> = HashMap::new();
    for (sec_idx, (nodes, _)) in sections.iter().enumerate() {
        let path = format!("text/sec{sec_idx}.xhtml");
        for &node in nodes {
            for bm in node.find_all("bookmarkStart") {
                if let Some(name) = attr_local(bm, "name")
                    && !name.is_empty()
                    && !name.starts_with("_GoBack")
                {
                    bookmarks.entry(name.to_owned()).or_insert_with(|| {
                        format!("{}#{}", address(&path), identifier("bm-", name))
                    });
                }
            }
        }
    }

    let mut counters = ListCounters::default();
    let mut used_footnotes: Vec<String> = Vec::new();
    let mut used_endnotes: Vec<String> = Vec::new();
    let mut used_comments: Vec<String> = Vec::new();
    let mut toc: Vec<TocEntry> = Vec::new();
    let mut heading_id = 0_usize;
    let mut chapters: Vec<Chapter> = Vec::with_capacity(sections.len() + 1);

    let mut ctx = RenderCtx {
        package: &package,
        rels: &rels,
        theme: &theme,
        styles: &styles,
        numbering: &numbering,
        bookmarks: &bookmarks,
        tracked: docx_options.tracked_changes,
        counters: &mut counters,
        used_footnotes: &mut used_footnotes,
        used_endnotes: &mut used_endnotes,
        used_comments: &mut used_comments,
        toc: &mut toc,
        heading_id: &mut heading_id,
        blocks_left: MAX_BLOCKS,
    };

    for (sec_idx, (nodes, sect_pr)) in sections.into_iter().enumerate() {
        let path = format!("text/sec{sec_idx}.xhtml");
        let page_css = build_section_css(&package, &rels, sect_pr);
        let is_rtl = sect_pr.is_some_and(|s| s.child("bidi").is_some());
        let body_attr = if is_rtl { " dir=\"rtl\"" } else { "" };

        let mut html_body = String::new();
        for node in nodes {
            ctx.render_block(node, &path, &mut html_body, 0);
        }

        let mut source = HtmlSource::xhtml(
            markup::document(title, language, body_attr, &html_body),
            path,
        );
        source.css.push(BASE_CSS.to_owned());
        if !page_css.is_empty() {
            source.css.push(page_css);
        }
        source.page = PageSizing::Document;
        chapters.push(Chapter::new(source));
    }

    // Append footnotes, endnotes, and comments as a dedicated notes chapter when referenced.
    if let Some(notes_chapter) =
        build_notes_chapter(&mut ctx, &footnotes, &endnotes, &comments, title, language)
    {
        chapters.push(notes_chapter);
    }

    let mut builder = Book::builder(DocumentFormat::Docx)
        .chapters(chapters)
        .resources(Arc::clone(&package.archive))
        .toc(toc);
    for (key, value) in metadata {
        builder = builder.metadata(key, value);
    }
    Ok(Arc::new(builder.build(options)))
}

// ---------------------------------------------------------------------------
// Styles & Inheritance
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct RunStyle {
    font: Option<String>,
    size_pt: Option<f32>,
    color: Option<String>,
    background: Option<String>,
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strike: Option<bool>,
    all_caps: Option<bool>,
    small_caps: Option<bool>,
    vert_align: Option<VertAlign>,
    rtl: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VertAlign {
    Baseline,
    Superscript,
    Subscript,
}

impl RunStyle {
    fn merge_from(&mut self, child: &Self) {
        if child.font.is_some() {
            self.font.clone_from(&child.font);
        }
        if child.size_pt.is_some() {
            self.size_pt = child.size_pt;
        }
        if child.color.is_some() {
            self.color.clone_from(&child.color);
        }
        if child.background.is_some() {
            self.background.clone_from(&child.background);
        }
        if child.bold.is_some() {
            self.bold = child.bold;
        }
        if child.italic.is_some() {
            self.italic = child.italic;
        }
        if child.underline.is_some() {
            self.underline = child.underline;
        }
        if child.strike.is_some() {
            self.strike = child.strike;
        }
        if child.all_caps.is_some() {
            self.all_caps = child.all_caps;
        }
        if child.small_caps.is_some() {
            self.small_caps = child.small_caps;
        }
        if child.vert_align.is_some() {
            self.vert_align = child.vert_align;
        }
        if child.rtl.is_some() {
            self.rtl = child.rtl;
        }
    }

    fn apply_css(&self, css: &mut Css) {
        if let Some(font) = &self.font {
            css.set("font-family", font_family(font));
        }
        if let Some(size) = self.size_pt {
            css.set("font-size", Pt(size));
        }
        if let Some(color) = &self.color {
            css.set("color", color);
        }
        if let Some(bg) = &self.background {
            css.set("background-color", bg);
        }
        if self.bold == Some(true) {
            css.set("font-weight", "bold");
        } else if self.bold == Some(false) {
            css.set("font-weight", "normal");
        }
        if self.italic == Some(true) {
            css.set("font-style", "italic");
        } else if self.italic == Some(false) {
            css.set("font-style", "normal");
        }
        match (self.underline == Some(true), self.strike == Some(true)) {
            (true, true) => css.set("text-decoration-line", "underline line-through"),
            (true, false) => css.set("text-decoration-line", "underline"),
            (false, true) => css.set("text-decoration-line", "line-through"),
            (false, false) => {}
        }
        if self.all_caps == Some(true) {
            css.set("text-transform", "uppercase");
        }
        if self.small_caps == Some(true) {
            css.set("font-variant", "small-caps");
        }
        match self.vert_align {
            Some(VertAlign::Superscript) => {
                css.set("vertical-align", "super");
                css.set("font-size", "0.75em");
            }
            Some(VertAlign::Subscript) => {
                css.set("vertical-align", "sub");
                css.set("font-size", "0.75em");
            }
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ParaStyle {
    align: Option<&'static str>,
    space_before: Option<f32>,
    space_after: Option<f32>,
    line_height: Option<String>,
    indent_left: Option<f32>,
    indent_right: Option<f32>,
    first_line: Option<f32>,
    background: Option<String>,
    border_top: Option<String>,
    border_bottom: Option<String>,
    border_left: Option<String>,
    border_right: Option<String>,
    keep_next: Option<bool>,
    keep_lines: Option<bool>,
    page_break_before: Option<bool>,
    bidi: Option<bool>,
    outline_lvl: Option<u8>,
    num_id: Option<String>,
    num_ilvl: Option<usize>,
}

impl ParaStyle {
    fn merge_from(&mut self, child: &Self) {
        if child.align.is_some() {
            self.align = child.align;
        }
        if child.space_before.is_some() {
            self.space_before = child.space_before;
        }
        if child.space_after.is_some() {
            self.space_after = child.space_after;
        }
        if child.line_height.is_some() {
            self.line_height.clone_from(&child.line_height);
        }
        if child.indent_left.is_some() {
            self.indent_left = child.indent_left;
        }
        if child.indent_right.is_some() {
            self.indent_right = child.indent_right;
        }
        if child.first_line.is_some() {
            self.first_line = child.first_line;
        }
        if child.background.is_some() {
            self.background.clone_from(&child.background);
        }
        if child.border_top.is_some() {
            self.border_top.clone_from(&child.border_top);
        }
        if child.border_bottom.is_some() {
            self.border_bottom.clone_from(&child.border_bottom);
        }
        if child.border_left.is_some() {
            self.border_left.clone_from(&child.border_left);
        }
        if child.border_right.is_some() {
            self.border_right.clone_from(&child.border_right);
        }
        if child.keep_next.is_some() {
            self.keep_next = child.keep_next;
        }
        if child.keep_lines.is_some() {
            self.keep_lines = child.keep_lines;
        }
        if child.page_break_before.is_some() {
            self.page_break_before = child.page_break_before;
        }
        if child.bidi.is_some() {
            self.bidi = child.bidi;
        }
        if child.outline_lvl.is_some() {
            self.outline_lvl = child.outline_lvl;
        }
        if child.num_id.is_some() {
            self.num_id.clone_from(&child.num_id);
        }
        if child.num_ilvl.is_some() {
            self.num_ilvl = child.num_ilvl;
        }
    }

    fn apply_css(&self, css: &mut Css) {
        if let Some(align) = self.align {
            css.set("text-align", align);
        }
        if let Some(v) = self.space_before {
            css.set("margin-top", Pt(v));
        }
        if let Some(v) = self.space_after {
            css.set("margin-bottom", Pt(v));
        }
        if let Some(lh) = &self.line_height {
            css.set("line-height", lh);
        }
        if let Some(v) = self.indent_left {
            css.set("margin-left", Pt(v));
        }
        if let Some(v) = self.indent_right {
            css.set("margin-right", Pt(v));
        }
        if let Some(v) = self.first_line {
            css.set("text-indent", Pt(v));
        }
        if let Some(bg) = &self.background {
            css.set("background-color", bg);
        }
        if let Some(b) = &self.border_top {
            css.set("border-top", b);
        }
        if let Some(b) = &self.border_bottom {
            css.set("border-bottom", b);
        }
        if let Some(b) = &self.border_left {
            css.set("border-left", b);
        }
        if let Some(b) = &self.border_right {
            css.set("border-right", b);
        }
        if self.keep_next == Some(true) {
            css.set("break-after", "avoid");
        }
        if self.keep_lines == Some(true) {
            css.set("break-inside", "avoid");
        }
        if self.page_break_before == Some(true) {
            css.set("break-before", "page");
        }
        if self.bidi == Some(true) {
            css.set("direction", "rtl");
        }
    }
}

#[derive(Debug, Clone, Default)]
struct TableBorders {
    top: Option<String>,
    bottom: Option<String>,
    left: Option<String>,
    right: Option<String>,
    inside_h: Option<String>,
    inside_v: Option<String>,
}

impl TableBorders {
    fn merge_from(&mut self, child: &Self) {
        if child.top.is_some() {
            self.top.clone_from(&child.top);
        }
        if child.bottom.is_some() {
            self.bottom.clone_from(&child.bottom);
        }
        if child.left.is_some() {
            self.left.clone_from(&child.left);
        }
        if child.right.is_some() {
            self.right.clone_from(&child.right);
        }
        if child.inside_h.is_some() {
            self.inside_h.clone_from(&child.inside_h);
        }
        if child.inside_v.is_some() {
            self.inside_v.clone_from(&child.inside_v);
        }
    }
}

#[derive(Debug, Clone, Default)]
struct StyleDef {
    based_on: Option<String>,
    para: ParaStyle,
    run: RunStyle,
    table_borders: TableBorders,
    table_shading: Option<String>,
}

#[derive(Debug, Default)]
struct Styles {
    default_para: ParaStyle,
    default_run: RunStyle,
    default_para_id: Option<String>,
    by_id: HashMap<String, StyleDef>,
}

impl Styles {
    fn read(package: &Package, path: &str, theme: &Theme) -> Self {
        let mut styles = Self::default();
        let Some(doc) = package.xml(path) else {
            return styles;
        };
        let Some(root) = doc.root() else {
            return styles;
        };
        if let Some(defaults) = root.child("docDefaults") {
            if let Some(rpr) = defaults.child("rPrDefault").and_then(|n| n.child("rPr")) {
                styles.default_run = parse_rpr(rpr, theme);
            }
            if let Some(ppr) = defaults.child("pPrDefault").and_then(|n| n.child("pPr")) {
                styles.default_para = parse_ppr(ppr, theme);
            }
        }
        for node in root.elements().filter(|n| n.matches("style")) {
            let Some(id) = attr_local(node, "styleId") else {
                continue;
            };
            let kind = attr_local(node, "type").unwrap_or("paragraph");
            let is_default = attr_local(node, "default")
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
            if is_default && kind == "paragraph" && styles.default_para_id.is_none() {
                styles.default_para_id = Some(id.to_owned());
            }
            let name = node
                .child("name")
                .and_then(|n| attr_local(n, "val"))
                .unwrap_or(id)
                .to_owned();
            let based_on = node
                .child("basedOn")
                .and_then(|n| attr_local(n, "val"))
                .map(str::to_owned);
            let mut para = node
                .child("pPr")
                .map(|p| parse_ppr(p, theme))
                .unwrap_or_default();
            if para.outline_lvl.is_none()
                && let Some(lvl) =
                    heading_level_from_name(&name).or_else(|| heading_level_from_name(id))
            {
                para.outline_lvl = Some(lvl - 1);
            }
            let run = node
                .child("rPr")
                .map(|r| parse_rpr(r, theme))
                .unwrap_or_default();
            let table_borders = node
                .child("tblPr")
                .and_then(|t| t.child("tblBorders"))
                .map(|b| parse_table_borders(b, theme))
                .unwrap_or_default();
            let table_shading = node
                .child("tblPr")
                .and_then(|t| t.child("shd"))
                .and_then(|s| parse_shading(s, theme));
            styles.by_id.insert(
                id.to_owned(),
                StyleDef {
                    based_on,
                    para,
                    run,
                    table_borders,
                    table_shading,
                },
            );
        }
        styles
    }

    /// Walks `basedOn` parents (root first) without looping.
    fn chain<'a>(&'a self, start: &'a str) -> Vec<&'a StyleDef> {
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
            let Some(def) = self.by_id.get(id) else {
                break;
            };
            chain.push(def);
            cursor = def.based_on.as_deref();
        }
        chain.reverse();
        chain
    }

    fn resolve_para(&self, style_id: Option<&str>) -> (ParaStyle, RunStyle) {
        let mut para = self.default_para.clone();
        let mut run = self.default_run.clone();
        let effective = style_id.or(self.default_para_id.as_deref());
        if let Some(id) = effective {
            for def in self.chain(id) {
                para.merge_from(&def.para);
                run.merge_from(&def.run);
            }
        }
        (para, run)
    }

    fn resolve_run(&self, para_run: &RunStyle, char_style: Option<&str>) -> RunStyle {
        let mut run = para_run.clone();
        if let Some(id) = char_style {
            for def in self.chain(id) {
                run.merge_from(&def.run);
            }
        }
        run
    }

    fn resolve_table(&self, style_id: Option<&str>) -> (TableBorders, Option<String>) {
        let mut borders = TableBorders::default();
        let mut shading = None;
        if let Some(id) = style_id {
            for def in self.chain(id) {
                borders.merge_from(&def.table_borders);
                if def.table_shading.is_some() {
                    shading.clone_from(&def.table_shading);
                }
            }
        }
        (borders, shading)
    }
}

fn heading_level_from_name(name: &str) -> Option<u8> {
    let lower = name.trim().to_ascii_lowercase();
    let rest = lower
        .strip_prefix("heading ")
        .or_else(|| lower.strip_prefix("heading"))?;
    let n: u8 = rest.trim().parse().ok()?;
    (1..=9).contains(&n).then_some(n)
}

fn on_off(node: Node<'_>) -> bool {
    !matches!(
        attr_local(node, "val"),
        Some("0" | "false" | "off" | "none")
    )
}

fn resolve_w_color(node: Node<'_>, attr_name: &str, theme: &Theme) -> Option<String> {
    if let Some(theme_name) = attr_local(node, "themeColor")
        && let Some(mut rgb) = theme.color(theme_name)
    {
        if let Some(tint) =
            attr_local(node, "themeTint").and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            rgb = apply_tint(rgb, f32::from(tint) / 255.0);
        }
        if let Some(shade) =
            attr_local(node, "themeShade").and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            rgb = apply_shade(rgb, f32::from(shade) / 255.0);
        }
        return Some(format_rgb(rgb));
    }
    let val = attr_local(node, attr_name)?;
    if val.eq_ignore_ascii_case("auto") || val.eq_ignore_ascii_case("none") {
        return None;
    }
    parse_hex_rgb(val).map(format_rgb)
}

fn parse_shading(node: Node<'_>, theme: &Theme) -> Option<String> {
    if let Some(theme_fill) = attr_local(node, "themeFill")
        && let Some(mut rgb) = theme.color(theme_fill)
    {
        if let Some(tint) =
            attr_local(node, "themeFillTint").and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            rgb = apply_tint(rgb, f32::from(tint) / 255.0);
        }
        if let Some(shade) =
            attr_local(node, "themeFillShade").and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            rgb = apply_shade(rgb, f32::from(shade) / 255.0);
        }
        return Some(format_rgb(rgb));
    }
    let fill = attr_local(node, "fill")?;
    if fill.eq_ignore_ascii_case("auto") || fill.eq_ignore_ascii_case("nil") {
        return None;
    }
    parse_hex_rgb(fill).map(format_rgb)
}

fn parse_border(node: Node<'_>, theme: &Theme) -> Option<String> {
    let val = attr_local(node, "val").unwrap_or("single");
    if matches!(val, "none" | "nil") {
        return Some("none".to_owned());
    }
    let css_style = match val {
        "dotted" => "dotted",
        "dashed" | "dashSmallGap" | "dotDash" | "dotDotDash" => "dashed",
        "double" | "triple" => "double",
        "inset" => "inset",
        "outset" => "outset",
        _ => "solid",
    };
    let eighths = attr_local(node, "sz")
        .and_then(|s| s.parse::<f32>().ok())
        .unwrap_or(4.0);
    let width = (eighths / 8.0).clamp(0.5, 12.0);
    let color = resolve_w_color(node, "color", theme).unwrap_or_else(|| "#000000".to_owned());
    Some(format!("{} {css_style} {color}", Pt(width)))
}

fn parse_table_borders(node: Node<'_>, theme: &Theme) -> TableBorders {
    TableBorders {
        top: node.child("top").and_then(|n| parse_border(n, theme)),
        bottom: node.child("bottom").and_then(|n| parse_border(n, theme)),
        left: node
            .child("left")
            .or_else(|| node.child("start"))
            .and_then(|n| parse_border(n, theme)),
        right: node
            .child("right")
            .or_else(|| node.child("end"))
            .and_then(|n| parse_border(n, theme)),
        inside_h: node.child("insideH").and_then(|n| parse_border(n, theme)),
        inside_v: node.child("insideV").and_then(|n| parse_border(n, theme)),
    }
}

fn parse_rpr(rpr: Node<'_>, theme: &Theme) -> RunStyle {
    let mut style = RunStyle::default();
    if let Some(fonts) = rpr.child("rFonts") {
        let chosen = attr_local(fonts, "ascii")
            .or_else(|| attr_local(fonts, "hAnsi"))
            .or_else(|| attr_local(fonts, "cs"))
            .or_else(|| attr_local(fonts, "eastAsia"))
            .map(str::to_owned)
            .or_else(|| {
                attr_local(fonts, "asciiTheme")
                    .or_else(|| attr_local(fonts, "hAnsiTheme"))
                    .or_else(|| attr_local(fonts, "csTheme"))
                    .and_then(|slot| theme.font(slot))
                    .map(str::to_owned)
            });
        if let Some(f) = chosen {
            style.font = Some(f);
        }
    }
    if let Some(sz) = rpr
        .child("sz")
        .and_then(|n| attr_local(n, "val"))
        .and_then(|v| v.parse::<f32>().ok())
        .filter(|&v| v > 0.0)
    {
        style.size_pt = Some(half_pt(sz));
    }
    if let Some(color) = rpr
        .child("color")
        .and_then(|n| resolve_w_color(n, "val", theme))
    {
        style.color = Some(color);
    }
    if let Some(hl) = rpr.child("highlight").and_then(|n| attr_local(n, "val"))
        && let Some(bg) = highlight_color(hl)
    {
        style.background = Some(bg.to_owned());
    }
    if let Some(shd) = rpr.child("shd").and_then(|n| parse_shading(n, theme)) {
        style.background = Some(shd);
    }
    if let Some(b) = rpr.child("b") {
        style.bold = Some(on_off(b));
    }
    if let Some(i) = rpr.child("i") {
        style.italic = Some(on_off(i));
    }
    if let Some(u) = rpr.child("u") {
        style.underline = Some(!matches!(attr_local(u, "val"), Some("none")));
    }
    if let Some(s) = rpr.child("strike").or_else(|| rpr.child("dstrike")) {
        style.strike = Some(on_off(s));
    }
    if let Some(c) = rpr.child("caps") {
        style.all_caps = Some(on_off(c));
    }
    if let Some(c) = rpr.child("smallCaps") {
        style.small_caps = Some(on_off(c));
    }
    if let Some(va) = rpr.child("vertAlign").and_then(|n| attr_local(n, "val")) {
        style.vert_align = Some(match va {
            "superscript" => VertAlign::Superscript,
            "subscript" => VertAlign::Subscript,
            _ => VertAlign::Baseline,
        });
    }
    if let Some(rtl) = rpr.child("rtl") {
        style.rtl = Some(on_off(rtl));
    }
    style
}

fn highlight_color(name: &str) -> Option<&'static str> {
    Some(match name {
        "yellow" => "#ffff00",
        "green" => "#00ff00",
        "cyan" => "#00ffff",
        "magenta" => "#ff00ff",
        "blue" => "#0000ff",
        "red" => "#ff0000",
        "darkBlue" => "#000080",
        "darkCyan" => "#008080",
        "darkGreen" => "#008000",
        "darkMagenta" => "#800080",
        "darkRed" => "#800000",
        "darkYellow" => "#808000",
        "darkGray" => "#808080",
        "lightGray" => "#c0c0c0",
        "black" => "#000000",
        "white" => "#ffffff",
        _ => return None,
    })
}

fn parse_ppr(ppr: Node<'_>, theme: &Theme) -> ParaStyle {
    let mut style = ParaStyle::default();
    if let Some(jc) = ppr.child("jc").and_then(|n| attr_local(n, "val")) {
        style.align = match jc {
            "left" | "start" => Some("left"),
            "right" | "end" => Some("right"),
            "center" => Some("center"),
            "both" | "distribute" => Some("justify"),
            _ => None,
        };
    }
    if let Some(sp) = ppr.child("spacing") {
        if let Some(before) = attr_local(sp, "before").and_then(|v| v.parse::<f32>().ok()) {
            style.space_before = Some(twips_to_pt(before).max(0.0));
        }
        if let Some(after) = attr_local(sp, "after").and_then(|v| v.parse::<f32>().ok()) {
            style.space_after = Some(twips_to_pt(after).max(0.0));
        }
        if let Some(line) = attr_local(sp, "line").and_then(|v| v.parse::<f32>().ok())
            && line > 0.0
        {
            let rule = attr_local(sp, "lineRule").unwrap_or("auto");
            if rule == "auto" {
                let factor = (line / 240.0).clamp(0.8, 4.0);
                style.line_height = Some(format!("{factor:.2}"));
            } else {
                style.line_height = Some(Pt(twips_to_pt(line).max(6.0)).to_string());
            }
        }
    }
    if let Some(ind) = ppr.child("ind") {
        if let Some(v) = attr_local(ind, "left")
            .or_else(|| attr_local(ind, "start"))
            .and_then(|s| s.parse::<f32>().ok())
        {
            style.indent_left = Some(twips_to_pt(v));
        }
        if let Some(v) = attr_local(ind, "right")
            .or_else(|| attr_local(ind, "end"))
            .and_then(|s| s.parse::<f32>().ok())
        {
            style.indent_right = Some(twips_to_pt(v));
        }
        if let Some(v) = attr_local(ind, "firstLine").and_then(|s| s.parse::<f32>().ok()) {
            style.first_line = Some(twips_to_pt(v));
        } else if let Some(v) = attr_local(ind, "hanging").and_then(|s| s.parse::<f32>().ok()) {
            style.first_line = Some(-twips_to_pt(v));
        }
    }
    if let Some(shd) = ppr.child("shd").and_then(|n| parse_shading(n, theme)) {
        style.background = Some(shd);
    }
    if let Some(pbdr) = ppr.child("pBdr") {
        style.border_top = pbdr.child("top").and_then(|n| parse_border(n, theme));
        style.border_bottom = pbdr.child("bottom").and_then(|n| parse_border(n, theme));
        style.border_left = pbdr
            .child("left")
            .or_else(|| pbdr.child("start"))
            .and_then(|n| parse_border(n, theme));
        style.border_right = pbdr
            .child("right")
            .or_else(|| pbdr.child("end"))
            .and_then(|n| parse_border(n, theme));
    }
    if let Some(kn) = ppr.child("keepNext") {
        style.keep_next = Some(on_off(kn));
    }
    if let Some(kl) = ppr.child("keepLines") {
        style.keep_lines = Some(on_off(kl));
    }
    if let Some(pb) = ppr.child("pageBreakBefore") {
        style.page_break_before = Some(on_off(pb));
    }
    if let Some(bidi) = ppr.child("bidi") {
        style.bidi = Some(on_off(bidi));
    }
    if let Some(lvl) = ppr
        .child("outlineLvl")
        .and_then(|n| attr_local(n, "val"))
        .and_then(|v| v.parse::<u8>().ok())
        .filter(|&v| v < 9)
    {
        style.outline_lvl = Some(lvl);
    }
    if let Some(num_pr) = ppr.child("numPr") {
        style.num_id = num_pr
            .child("numId")
            .and_then(|n| attr_local(n, "val"))
            .map(str::to_owned);
        style.num_ilvl = num_pr
            .child("ilvl")
            .and_then(|n| attr_local(n, "val"))
            .and_then(|v| v.parse::<usize>().ok())
            .map(|v| v.min(8));
    }
    style
}

// ---------------------------------------------------------------------------
// Numbering (`word/numbering.xml`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct LevelDef {
    start: usize,
    format: String,
    text: String,
    indent_left: Option<f32>,
}

impl Default for LevelDef {
    fn default() -> Self {
        Self {
            start: 1,
            format: "decimal".to_owned(),
            text: "%1.".to_owned(),
            indent_left: None,
        }
    }
}

#[derive(Debug, Default)]
struct Numbering {
    /// `numId` -> per-level definitions (0..=8).
    nums: HashMap<String, HashMap<usize, LevelDef>>,
}

impl Numbering {
    fn read(package: &Package, path: &str) -> Self {
        let mut out = Self::default();
        let Some(doc) = package.xml(path) else {
            return out;
        };
        let Some(root) = doc.root() else {
            return out;
        };
        let mut abstracts: HashMap<String, HashMap<usize, LevelDef>> = HashMap::new();
        for abs in root.elements().filter(|n| n.matches("abstractNum")) {
            let Some(id) = attr_local(abs, "abstractNumId") else {
                continue;
            };
            let mut levels = HashMap::new();
            for lvl in abs.elements().filter(|n| n.matches("lvl")) {
                let Some(ilvl) = attr_local(lvl, "ilvl").and_then(|v| v.parse::<usize>().ok())
                else {
                    continue;
                };
                levels.insert(ilvl, parse_level_def(lvl));
            }
            abstracts.insert(id.to_owned(), levels);
        }
        for num in root.elements().filter(|n| n.matches("num")) {
            let Some(num_id) = attr_local(num, "numId") else {
                continue;
            };
            let Some(abs_id) = num
                .child("abstractNumId")
                .and_then(|n| attr_local(n, "val"))
            else {
                continue;
            };
            let mut levels = abstracts.get(abs_id).cloned().unwrap_or_default();
            for ov in num.elements().filter(|n| n.matches("lvlOverride")) {
                let Some(ilvl) = attr_local(ov, "ilvl").and_then(|v| v.parse::<usize>().ok())
                else {
                    continue;
                };
                if let Some(lvl) = ov.child("lvl") {
                    levels.insert(ilvl, parse_level_def(lvl));
                } else if let Some(start) = ov
                    .child("startOverride")
                    .and_then(|n| attr_local(n, "val"))
                    .and_then(|v| v.parse::<usize>().ok())
                {
                    levels.entry(ilvl).or_default().start = start;
                }
            }
            out.nums.insert(num_id.to_owned(), levels);
        }
        out
    }

    fn level(&self, num_id: &str, ilvl: usize) -> Option<&LevelDef> {
        self.nums.get(num_id)?.get(&ilvl)
    }
}

fn parse_level_def(lvl: Node<'_>) -> LevelDef {
    let start = lvl
        .child("start")
        .and_then(|n| attr_local(n, "val"))
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1);
    let format = lvl
        .child("numFmt")
        .and_then(|n| attr_local(n, "val"))
        .unwrap_or("decimal")
        .to_owned();
    let text = lvl
        .child("lvlText")
        .and_then(|n| attr_local(n, "val"))
        .unwrap_or("%1.")
        .to_owned();
    let indent_left = lvl
        .child("pPr")
        .and_then(|p| p.child("ind"))
        .and_then(|i| attr_local(i, "left").or_else(|| attr_local(i, "start")))
        .and_then(|v| v.parse::<f32>().ok())
        .map(twips_to_pt);
    LevelDef {
        start,
        format,
        text,
        indent_left,
    }
}

#[derive(Debug, Default)]
struct ListCounters {
    /// `numId` -> array of current counter values per level (0..9).
    state: HashMap<String, [Option<usize>; 9]>,
}

impl ListCounters {
    fn next_marker(&mut self, numbering: &Numbering, num_id: &str, ilvl: usize) -> (String, f32) {
        let ilvl = ilvl.min(8);
        let levels = numbering.nums.get(num_id);
        let def = levels.and_then(|m| m.get(&ilvl));
        let indent = def
            .and_then(|d| d.indent_left)
            .unwrap_or((ilvl as f32 + 1.0) * 18.0);
        let counts = self.state.entry(num_id.to_owned()).or_insert([None; 9]);

        // Advance this level and reset deeper levels.
        let start = def.map_or(1, |d| d.start);
        counts[ilvl] = Some(match counts[ilvl] {
            Some(prev) => prev.saturating_add(1),
            None => start,
        });
        for deeper in &mut counts[ilvl + 1..] {
            *deeper = None;
        }

        let Some(def) = def else {
            return ("• ".to_owned(), indent);
        };
        if def.format == "none" {
            return (String::new(), indent);
        }
        if def.format == "bullet" {
            let bullet = match def.text.trim() {
                "" | "\u{F0B7}" | "\u{F0A7}" | "\u{F076}" => "•",
                "o" | "\u{F06F}" => "◦",
                other => other,
            };
            return (format!("{bullet} "), indent);
        }

        let mut out = String::new();
        let mut chars = def.text.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '%'
                && let Some(&digit) = chars.peek()
                && ('1'..='9').contains(&digit)
            {
                chars.next();
                let idx = (digit as u8 - b'1') as usize;
                let lvl_def = numbering.level(num_id, idx);
                let val = counts[idx].unwrap_or_else(|| lvl_def.map_or(1, |d| d.start));
                let fmt = lvl_def.map_or("decimal", |d| d.format.as_str());
                out.push_str(&format_number(val, fmt));
            } else {
                out.push(c);
            }
        }
        if !out.ends_with(' ') {
            out.push(' ');
        }
        (out, indent)
    }
}

fn format_number(n: usize, fmt: &str) -> String {
    match fmt {
        "lowerRoman" => roman(n, false),
        "upperRoman" => roman(n, true),
        "lowerLetter" => alpha_label(n, false),
        "upperLetter" => alpha_label(n, true),
        "decimalZero" => format!("{n:02}"),
        "none" => String::new(),
        _ => n.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Section `@page` CSS (page size, margins, headers & footers, columns)
// ---------------------------------------------------------------------------

fn build_section_css(package: &Package, rels: &Relationships, sect_pr: Option<Node<'_>>) -> String {
    let Some(sect) = sect_pr else {
        return "@page { size: 612pt 792pt; margin: 72pt; }".to_owned();
    };
    let (mut width, mut height) = (612.0_f32, 792.0_f32);
    if let Some(pg_sz) = sect.child("pgSz") {
        if let Some(w) = attr_local(pg_sz, "w").and_then(|v| v.parse::<f32>().ok()) {
            width = twips_to_pt(w).clamp(72.0, 14_400.0);
        }
        if let Some(h) = attr_local(pg_sz, "h").and_then(|v| v.parse::<f32>().ok()) {
            height = twips_to_pt(h).clamp(72.0, 14_400.0);
        }
        if attr_local(pg_sz, "orient") == Some("landscape") && width < height {
            std::mem::swap(&mut width, &mut height);
        }
    }

    let (mut top, mut right, mut bottom, mut left) = (72.0_f32, 72.0_f32, 72.0_f32, 72.0_f32);
    if let Some(pg_mar) = sect.child("pgMar") {
        let get = |name| {
            attr_local(pg_mar, name)
                .and_then(|v| v.parse::<f32>().ok())
                .map(|v| twips_to_pt(v).clamp(0.0, 400.0))
        };
        if let Some(v) = get("top") {
            top = v;
        }
        if let Some(v) = get("right") {
            right = v;
        }
        if let Some(v) = get("bottom") {
            bottom = v;
        }
        if let Some(v) = get("left") {
            left = v;
        }
    }

    let mut css = format!(
        "@page {{ size: {} {}; margin: {} {} {} {};",
        Pt(width),
        Pt(height),
        Pt(top),
        Pt(right),
        Pt(bottom),
        Pt(left)
    );

    let mut first_rule = String::new();
    let mut even_rule = String::new();
    for child in sect.elements() {
        let is_header = child.matches("headerReference");
        let is_footer = child.matches("footerReference");
        if !is_header && !is_footer {
            continue;
        }
        let kind = attr_local(child, "type").unwrap_or("default");
        let Some(rid) = attr_local(child, "id") else {
            continue;
        };
        let Some(rel) = rels.get(rid) else {
            continue;
        };
        let Some(content_expr) = read_header_footer_content(package, &rel.target) else {
            continue;
        };
        let box_name = if is_header {
            "@top-center"
        } else {
            "@bottom-center"
        };
        let decl =
            format!(" {box_name} {{ content: {content_expr}; font-size: 9pt; color: #555; }}");
        match kind {
            "first" => first_rule.push_str(&decl),
            "even" => even_rule.push_str(&decl),
            _ => css.push_str(&decl),
        }
    }
    css.push_str(" }");

    if !first_rule.is_empty() && sect.child("titlePg").is_some() {
        let _ = write!(css, " @page :first {{{first_rule} }}");
    }
    if !even_rule.is_empty() {
        let _ = write!(css, " @page :left {{{even_rule} }}");
    }
    if let Some(cols) = sect.child("cols")
        && let Some(num) = attr_local(cols, "num")
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| (2..=6).contains(&n))
    {
        let gap = attr_local(cols, "space")
            .and_then(|v| v.parse::<f32>().ok())
            .map(twips_to_pt)
            .unwrap_or(18.0);
        let _ = write!(
            css,
            " body {{ column-count: {num}; column-gap: {}; }}",
            Pt(gap)
        );
    }
    css
}

/// Extracts a CSS `content` expression from a header or footer XML part, mapping `PAGE` and
/// `NUMPAGES` fields to CSS `counter(page)` / `counter(pages)`.
fn read_header_footer_content(package: &Package, path: &str) -> Option<String> {
    let doc = package.xml(path)?;
    let root = doc.root()?;
    let mut parts: Vec<String> = Vec::new();
    let mut in_field = false;
    let mut in_result = false;
    let mut instr = String::new();
    let mut literal = String::new();

    let flush_lit = |literal: &mut String, parts: &mut Vec<String>| {
        let clean = squeeze(literal);
        if !clean.is_empty() {
            let escaped = clean.replace('\\', "\\\\").replace('"', "\\\"");
            parts.push(format!("\"{escaped}\""));
        }
        literal.clear();
    };

    for node in root.descendants() {
        if !node.is_element() {
            continue;
        }
        match node.local_name() {
            "fldSimple" => {
                if let Some(fi) = attr_local(node, "instr") {
                    let word = fi.split_whitespace().next().unwrap_or_default();
                    if word.eq_ignore_ascii_case("PAGE") {
                        flush_lit(&mut literal, &mut parts);
                        parts.push("counter(page)".to_owned());
                    } else if word.eq_ignore_ascii_case("NUMPAGES") {
                        flush_lit(&mut literal, &mut parts);
                        parts.push("counter(pages)".to_owned());
                    }
                }
            }
            "fldChar" => match attr_local(node, "fldCharType") {
                Some("begin") => {
                    in_field = true;
                    in_result = false;
                    instr.clear();
                }
                Some("separate") => {
                    in_result = true;
                    let word = instr.split_whitespace().next().unwrap_or_default();
                    if word.eq_ignore_ascii_case("PAGE") {
                        flush_lit(&mut literal, &mut parts);
                        parts.push("counter(page)".to_owned());
                    } else if word.eq_ignore_ascii_case("NUMPAGES") {
                        flush_lit(&mut literal, &mut parts);
                        parts.push("counter(pages)".to_owned());
                    }
                }
                Some("end") => {
                    in_field = false;
                    in_result = false;
                    instr.clear();
                }
                _ => {}
            },
            "instrText" if in_field && !in_result => {
                instr.push_str(&node.text());
            }
            "t" => {
                let suppress = in_field
                    && in_result
                    && instr.split_whitespace().next().is_some_and(|w| {
                        w.eq_ignore_ascii_case("PAGE") || w.eq_ignore_ascii_case("NUMPAGES")
                    });
                if !suppress && (!in_field || in_result) {
                    literal.push_str(&node.text());
                }
            }
            "tab" => literal.push(' '),
            _ => {}
        }
    }
    flush_lit(&mut literal, &mut parts);
    (!parts.is_empty()).then(|| parts.join(" \" \" "))
}

// ---------------------------------------------------------------------------
// Footnotes, Endnotes, and Comments
// ---------------------------------------------------------------------------

struct NoteStore {
    doc: Option<Document>,
    rels: Relationships,
    tag_name: &'static str,
}

fn read_notes(package: &Package, path: Option<&str>, tag_name: &'static str) -> NoteStore {
    let Some(path) = path else {
        return NoteStore {
            doc: None,
            rels: HashMap::new(),
            tag_name,
        };
    };
    NoteStore {
        doc: package.xml(path),
        rels: package.relationships(path),
        tag_name,
    }
}

fn build_notes_chapter(
    ctx: &mut RenderCtx<'_>,
    footnotes: &NoteStore,
    endnotes: &NoteStore,
    comments: &NoteStore,
    title: &str,
    language: Option<&str>,
) -> Option<Chapter> {
    if ctx.used_footnotes.is_empty() && ctx.used_endnotes.is_empty() && ctx.used_comments.is_empty()
    {
        return None;
    }
    let mut out = String::new();
    let fn_ids = ctx.used_footnotes.clone();
    let en_ids = ctx.used_endnotes.clone();
    let cm_ids = ctx.used_comments.clone();
    let notes_path = "text/notes.xhtml";

    render_note_group(
        ctx,
        footnotes,
        &fn_ids,
        "Footnotes",
        "fn",
        notes_path,
        &mut out,
    );
    render_note_group(
        ctx, endnotes, &en_ids, "Endnotes", "en", notes_path, &mut out,
    );
    render_note_group(
        ctx, comments, &cm_ids, "Comments", "cm", notes_path, &mut out,
    );

    if out.is_empty() {
        return None;
    }
    let mut source = HtmlSource::xhtml(markup::document(title, language, "", &out), notes_path);
    source.css.push(BASE_CSS.to_owned());
    source.page = PageSizing::Document;
    Some(Chapter::new(source))
}

fn render_note_group(
    ctx: &mut RenderCtx<'_>,
    store: &NoteStore,
    ids: &[String],
    heading: &str,
    prefix: &str,
    path: &str,
    out: &mut String,
) {
    if ids.is_empty() {
        return;
    }
    let Some(doc) = &store.doc else {
        return;
    };
    let Some(root) = doc.root() else {
        return;
    };
    let mut note_ctx = ctx.with_rels(&store.rels);

    let _ = write!(out, "<div class=\"notes-section\"><h3>{heading}</h3>");
    for (idx, id) in ids.iter().enumerate() {
        let Some(note) = root
            .elements()
            .find(|n| n.matches(store.tag_name) && attr_local(*n, "id") == Some(id.as_str()))
        else {
            continue;
        };
        let label = idx + 1;
        let note_id = identifier(&format!("{prefix}-"), id);
        let author_attr = attr_local(note, "author")
            .map(|a| format!(" ({})", escape_attribute(a)))
            .unwrap_or_default();
        let _ = write!(
            out,
            "<div id=\"{}\"><strong>[{label}]{author_attr}</strong> ",
            escape_attribute(&note_id)
        );
        for child in note.elements() {
            note_ctx.render_block(child, path, out, 0);
        }
        out.push_str("</div>");
    }
    out.push_str("</div>");
    let remaining = note_ctx.blocks_left;
    ctx.blocks_left = remaining;
}

// ---------------------------------------------------------------------------
// Body, Paragraph, Run, Field, Image, and Table Rendering
// ---------------------------------------------------------------------------

struct RenderCtx<'a> {
    package: &'a Package,
    rels: &'a Relationships,
    theme: &'a Theme,
    styles: &'a Styles,
    numbering: &'a Numbering,
    bookmarks: &'a HashMap<String, String>,
    tracked: TrackedChanges,
    counters: &'a mut ListCounters,
    used_footnotes: &'a mut Vec<String>,
    used_endnotes: &'a mut Vec<String>,
    used_comments: &'a mut Vec<String>,
    toc: &'a mut Vec<TocEntry>,
    heading_id: &'a mut usize,
    blocks_left: usize,
}

impl RenderCtx<'_> {
    fn with_rels<'r>(&'r mut self, rels: &'r Relationships) -> RenderCtx<'r> {
        RenderCtx {
            package: self.package,
            rels,
            theme: self.theme,
            styles: self.styles,
            numbering: self.numbering,
            bookmarks: self.bookmarks,
            tracked: self.tracked,
            counters: self.counters,
            used_footnotes: self.used_footnotes,
            used_endnotes: self.used_endnotes,
            used_comments: self.used_comments,
            toc: self.toc,
            heading_id: self.heading_id,
            blocks_left: self.blocks_left,
        }
    }

    fn render_block(&mut self, node: Node<'_>, path: &str, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH || self.blocks_left == 0 {
            return;
        }
        self.blocks_left -= 1;
        match node.local_name() {
            "p" => self.render_paragraph(node, path, out, depth),
            "tbl" => self.render_table(node, path, out, depth),
            "sdt" => {
                if let Some(content) = node.child("sdtContent") {
                    for child in content.elements() {
                        self.render_block(child, path, out, depth + 1);
                    }
                }
            }
            "oMathPara" | "oMath" => {
                out.push_str(&omml_to_mathml(node, true));
            }
            "ins" | "moveTo" => {
                if self.tracked != TrackedChanges::Reject {
                    for child in node.elements() {
                        self.render_block(child, path, out, depth + 1);
                    }
                }
            }
            "del" | "moveFrom" => {
                if self.tracked != TrackedChanges::Accept {
                    for child in node.elements() {
                        self.render_block(child, path, out, depth + 1);
                    }
                }
            }
            "bookmarkStart" => {
                if let Some(name) = attr_local(node, "name")
                    && !name.is_empty()
                    && !name.starts_with("_GoBack")
                {
                    let _ = write!(
                        out,
                        "<a id=\"{}\"></a>",
                        escape_attribute(&identifier("bm-", name))
                    );
                }
            }
            _ => {}
        }
    }

    fn render_paragraph(&mut self, para: Node<'_>, path: &str, out: &mut String, depth: usize) {
        let ppr = para.child("pPr");
        let style_id = ppr
            .and_then(|p| p.child("pStyle"))
            .and_then(|s| attr_local(s, "val"));
        let (mut pstyle, mut rstyle) = self.styles.resolve_para(style_id);
        if let Some(ppr_node) = ppr {
            let direct_p = parse_ppr(ppr_node, self.theme);
            pstyle.merge_from(&direct_p);
            if let Some(rpr) = ppr_node.child("rPr") {
                rstyle.merge_from(&parse_rpr(rpr, self.theme));
            }
        }

        let mut list_prefix = None;
        if let Some(num_id) = &pstyle.num_id
            && num_id != "0"
        {
            let ilvl = pstyle.num_ilvl.unwrap_or(0);
            let (marker, default_indent) = self.counters.next_marker(self.numbering, num_id, ilvl);
            if pstyle.indent_left.is_none() {
                pstyle.indent_left = Some(default_indent);
            }
            if !marker.is_empty() {
                list_prefix = Some(marker);
            }
        }

        let mut css = Css::default();
        pstyle.apply_css(&mut css);
        rstyle.apply_css(&mut css);

        let heading_level = pstyle.outline_lvl.map(|l| (l as usize + 1).clamp(1, 6));
        let tag_name = match heading_level {
            Some(1) => "h1",
            Some(2) => "h2",
            Some(3) => "h3",
            Some(4) => "h4",
            Some(5) => "h5",
            Some(6) => "h6",
            _ => "p",
        };

        let mut anchor_id = None;
        if heading_level.is_some() && depth == 0 {
            *self.heading_id += 1;
            let id = format!("hdg_{}", *self.heading_id);
            let text = squeeze(&para.text());
            if !text.is_empty() {
                self.toc
                    .push(TocEntry::new(text, format!("{}#{id}", address(path))));
                anchor_id = Some(id);
            }
        }

        let _ = write!(out, "<{tag_name}");
        if let Some(id) = &anchor_id {
            let _ = write!(out, " id=\"{id}\"");
        }
        if pstyle.bidi == Some(true) {
            out.push_str(" dir=\"rtl\"");
        }
        out.push_str(&css.attribute());
        out.push('>');

        if let Some(marker) = list_prefix {
            out.push_str("<span>");
            push_text(out, &marker);
            out.push_str("</span>");
        }

        let mut field = FieldState::default();
        let before_len = out.len();
        self.render_para_children(para, path, &rstyle, &mut field, out, depth);
        if field.link_open {
            out.push_str("</a>");
        }
        if out.len() == before_len {
            out.push_str("&#160;");
        }
        let _ = write!(out, "</{tag_name}>");
    }

    fn render_para_children(
        &mut self,
        parent: Node<'_>,
        path: &str,
        para_run: &RunStyle,
        field: &mut FieldState,
        out: &mut String,
        depth: usize,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        for child in parent.elements() {
            match child.local_name() {
                "pPr" => {}
                "r" => self.render_run(child, path, para_run, field, out, depth + 1),
                "hyperlink" => self.render_hyperlink(child, path, para_run, field, out, depth + 1),
                "fldSimple" => {
                    let instr = attr_local(child, "instr").unwrap_or_default();
                    let link = parse_field_hyperlink(instr, self.bookmarks);
                    if let Some(href) = &link {
                        let _ = write!(out, "<a href=\"{}\">", escape_attribute(href));
                    }
                    self.render_para_children(child, path, para_run, field, out, depth + 1);
                    if link.is_some() {
                        out.push_str("</a>");
                    }
                }
                "bookmarkStart" => {
                    if let Some(name) = attr_local(child, "name")
                        && !name.is_empty()
                        && !name.starts_with("_GoBack")
                    {
                        let _ = write!(
                            out,
                            "<a id=\"{}\"></a>",
                            escape_attribute(&identifier("bm-", name))
                        );
                    }
                }
                "oMath" | "oMathPara" => {
                    let is_block = child.matches("oMathPara");
                    out.push_str(&omml_to_mathml(child, is_block));
                }
                "ins" | "moveTo" => match self.tracked {
                    TrackedChanges::Accept => {
                        self.render_para_children(child, path, para_run, field, out, depth + 1);
                    }
                    TrackedChanges::Reject => {}
                    TrackedChanges::Show => {
                        out.push_str("<ins class=\"tracked\">");
                        self.render_para_children(child, path, para_run, field, out, depth + 1);
                        out.push_str("</ins>");
                    }
                },
                "del" | "moveFrom" => match self.tracked {
                    TrackedChanges::Accept => {}
                    TrackedChanges::Reject => {
                        self.render_deleted_children(child, path, para_run, field, out, depth + 1);
                    }
                    TrackedChanges::Show => {
                        out.push_str("<del class=\"tracked\">");
                        self.render_deleted_children(child, path, para_run, field, out, depth + 1);
                        out.push_str("</del>");
                    }
                },
                "sdt" => {
                    if let Some(content) = child.child("sdtContent") {
                        self.render_para_children(content, path, para_run, field, out, depth + 1);
                    }
                }
                "smartTag" => {
                    self.render_para_children(child, path, para_run, field, out, depth + 1);
                }
                "commentReference" => {
                    if let Some(id) = attr_local(child, "id") {
                        let num = record_note_ref(self.used_comments, id);
                        let _ = write!(
                            out,
                            "<span class=\"comment-ref\"><a href=\"/text/notes.xhtml#{}\">[c{num}]</a></span>",
                            escape_attribute(&identifier("cm-", id))
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn render_deleted_children(
        &mut self,
        parent: Node<'_>,
        path: &str,
        para_run: &RunStyle,
        field: &mut FieldState,
        out: &mut String,
        depth: usize,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        let prev_deleted = field.in_deleted;
        field.in_deleted = true;
        for child in parent.elements() {
            if child.matches("r") {
                self.render_run(child, path, para_run, field, out, depth + 1);
            } else {
                self.render_deleted_children(child, path, para_run, field, out, depth + 1);
            }
        }
        field.in_deleted = prev_deleted;
    }

    fn render_hyperlink(
        &mut self,
        node: Node<'_>,
        path: &str,
        para_run: &RunStyle,
        field: &mut FieldState,
        out: &mut String,
        depth: usize,
    ) {
        let href = attr_local(node, "id")
            .and_then(|rid| self.rels.get(rid))
            .map(|rel| {
                if rel.is_external {
                    rel.target.clone()
                } else {
                    address(&rel.target)
                }
            })
            .or_else(|| {
                attr_local(node, "anchor").map(|anchor| {
                    self.bookmarks
                        .get(anchor)
                        .cloned()
                        .unwrap_or_else(|| format!("#{}", identifier("bm-", anchor)))
                })
            });
        if let Some(href) = &href {
            let _ = write!(out, "<a href=\"{}\">", escape_attribute(href));
        }
        self.render_para_children(node, path, para_run, field, out, depth);
        if href.is_some() {
            out.push_str("</a>");
        }
    }

    fn render_run(
        &mut self,
        run: Node<'_>,
        path: &str,
        para_run: &RunStyle,
        field: &mut FieldState,
        out: &mut String,
        depth: usize,
    ) {
        let is_deleted = field.in_deleted;
        if depth > MAX_DEPTH {
            return;
        }
        let rpr = run.child("rPr");
        let char_style = rpr
            .and_then(|r| r.child("rStyle"))
            .and_then(|s| attr_local(s, "val"));
        let mut rstyle = self.styles.resolve_run(para_run, char_style);
        if let Some(rpr_node) = rpr {
            if rpr_node.child("vanish").is_some_and(on_off) {
                return;
            }
            rstyle.merge_from(&parse_rpr(rpr_node, self.theme));
        }

        let mut css = Css::default();
        rstyle.apply_css(&mut css);
        let dir_attr = if rstyle.rtl == Some(true) {
            " dir=\"rtl\""
        } else {
            ""
        };
        let style_attr = css.attribute();

        let mut inner = String::new();
        for child in run.elements() {
            match child.local_name() {
                "rPr" => {}
                "fldChar" => match attr_local(child, "fldCharType") {
                    Some("begin") => {
                        field.depth += 1;
                        if field.depth == 1 {
                            field.in_result = false;
                            field.instr.clear();
                        }
                    }
                    Some("separate") if field.depth == 1 => {
                        field.in_result = true;
                        if let Some(href) = parse_field_hyperlink(&field.instr, self.bookmarks) {
                            if field.link_open {
                                out.push_str("</a>");
                            }
                            let _ = write!(out, "<a href=\"{}\">", escape_attribute(&href));
                            field.link_open = true;
                        }
                    }
                    Some("end") => {
                        if field.depth == 1 {
                            if field.link_open {
                                out.push_str("</a>");
                                field.link_open = false;
                            }
                            field.in_result = false;
                            field.instr.clear();
                        }
                        field.depth = field.depth.saturating_sub(1);
                    }
                    _ => {}
                },
                "instrText" => {
                    if field.depth > 0 && !field.in_result {
                        field.instr.push_str(&child.text());
                    }
                }
                "t" if !is_deleted => {
                    if field.depth == 0 || field.in_result {
                        push_text(&mut inner, &child.text());
                    }
                }
                "delText" if is_deleted => {
                    push_text(&mut inner, &child.text());
                }
                "tab" => inner.push_str("&#160;&#160;&#160;&#160;"),
                "br" | "cr" => {
                    if attr_local(child, "type") == Some("page") {
                        inner.push_str("<span style=\"display:block;break-before:page\"></span>");
                    } else {
                        inner.push_str("<br/>");
                    }
                }
                "noBreakHyphen" => inner.push('\u{2011}'),
                "softHyphen" => inner.push('\u{00AD}'),
                "footnoteReference" => {
                    if let Some(id) = attr_local(child, "id") {
                        let num = record_note_ref(self.used_footnotes, id);
                        let _ = write!(
                            inner,
                            "<sup><a class=\"note-ref\" href=\"/text/notes.xhtml#{}\">{num}</a></sup>",
                            escape_attribute(&identifier("fn-", id))
                        );
                    }
                }
                "endnoteReference" => {
                    if let Some(id) = attr_local(child, "id") {
                        let num = record_note_ref(self.used_endnotes, id);
                        let _ = write!(
                            inner,
                            "<sup><a class=\"note-ref\" href=\"/text/notes.xhtml#{}\">{}</a></sup>",
                            escape_attribute(&identifier("en-", id)),
                            roman(num, false)
                        );
                    }
                }
                "commentReference" => {
                    if let Some(id) = attr_local(child, "id") {
                        let num = record_note_ref(self.used_comments, id);
                        let _ = write!(
                            inner,
                            "<span class=\"comment-ref\"><a href=\"/text/notes.xhtml#{}\">[c{num}]</a></span>",
                            escape_attribute(&identifier("cm-", id))
                        );
                    }
                }
                "drawing" => {
                    self.render_drawing(child, path, &mut inner, depth + 1);
                }
                "pict" => {
                    self.render_vml_pict(child, path, &mut inner, depth + 1);
                }
                "AlternateContent" => {
                    // Render Choice if it holds a drawing or textbox; otherwise Fallback (never both).
                    let branch = child
                        .child("Choice")
                        .filter(|c| c.find("drawing").is_some() || c.find("txbxContent").is_some())
                        .or_else(|| child.child("Fallback"));
                    if let Some(branch) = branch {
                        for sub in branch.elements() {
                            match sub.local_name() {
                                "drawing" => self.render_drawing(sub, path, &mut inner, depth + 1),
                                "pict" => self.render_vml_pict(sub, path, &mut inner, depth + 1),
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if inner.is_empty() {
            return;
        }
        if style_attr.is_empty() && dir_attr.is_empty() {
            out.push_str(&inner);
        } else {
            let _ = write!(out, "<span{dir_attr}{style_attr}>{inner}</span>");
        }
    }

    fn render_drawing(&mut self, drawing: Node<'_>, path: &str, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let anchor = drawing.child("anchor");
        let container = drawing.child("inline").or(anchor).unwrap_or(drawing);

        let extent = container.child("extent").and_then(|e| {
            let cx = attr_local(e, "cx")?.parse::<f32>().ok()?;
            let cy = attr_local(e, "cy")?.parse::<f32>().ok()?;
            Some((emu_to_pt(cx), emu_to_pt(cy)))
        });

        let float_side = anchor.and_then(|a| {
            let wraps = a.child("wrapSquare").is_some() || a.child("wrapTight").is_some();
            if !wraps {
                return None;
            }
            let align = a
                .child("positionH")
                .and_then(|p| p.child("align"))
                .map(Node::text);
            match align.as_deref() {
                Some("left") => Some("left"),
                Some("right") => Some("right"),
                _ => None,
            }
        });

        // Embedded text box (`wps:txbx` -> `w:txbxContent`).
        if let Some(txbx) = container.find("txbxContent") {
            let mut css = Css::default();
            if let Some((w, _)) = extent
                && w > 10.0
            {
                css.set("width", Pt(w));
            }
            if let Some(side) = float_side {
                css.set("float", side);
                css.set("margin", "4pt 8pt");
            }
            let _ = write!(out, "<div class=\"textbox\"{}>", css.attribute());
            for child in txbx.elements() {
                self.render_block(child, path, out, depth + 1);
            }
            out.push_str("</div>");
            return;
        }

        // Embedded raster/SVG image (`a:blip r:embed="..."`).
        if let Some(blip) = container.find("blip")
            && let Some(rid) = attr_local(blip, "embed")
            && let Some(rel) = self.rels.get(rid)
            && !rel.is_external
            && self.package.archive.contains(&rel.target)
        {
            let mut css = Css::default();
            if let Some((w, h)) = extent
                && w > 0.0
                && h > 0.0
            {
                css.set("width", Pt(w));
                css.set("height", Pt(h));
            }
            if let Some(side) = float_side {
                css.set("float", side);
                css.set("margin", "4pt 8pt");
            }
            let alt = container
                .child("docPr")
                .and_then(|d| attr_local(d, "descr").or_else(|| attr_local(d, "name")))
                .unwrap_or("");
            let _ = write!(
                out,
                "<img src=\"{}\" alt=\"{}\"{}/>",
                escape_attribute(&address(&rel.target)),
                escape_attribute(alt),
                css.attribute()
            );
        }
    }

    fn render_vml_pict(&mut self, pict: Node<'_>, path: &str, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        if let Some(txbx) = pict.find("txbxContent") {
            out.push_str("<div class=\"textbox\">");
            for child in txbx.elements() {
                self.render_block(child, path, out, depth + 1);
            }
            out.push_str("</div>");
            return;
        }
        if let Some(img) = pict.find("imagedata")
            && let Some(rid) = attr_local(img, "id")
            && let Some(rel) = self.rels.get(rid)
            && !rel.is_external
            && self.package.archive.contains(&rel.target)
        {
            let _ = write!(
                out,
                "<img src=\"{}\" alt=\"\"/>",
                escape_attribute(&address(&rel.target))
            );
        }
    }

    fn render_table(&mut self, tbl: Node<'_>, path: &str, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let tbl_pr = tbl.child("tblPr");
        let tbl_style_id = tbl_pr
            .and_then(|p| p.child("tblStyle"))
            .and_then(|s| attr_local(s, "val"));
        let (mut borders, mut default_shd) = self.styles.resolve_table(tbl_style_id);
        let mut tbl_css = Css::default();
        if let Some(pr) = tbl_pr {
            if let Some(b) = pr.child("tblBorders") {
                borders.merge_from(&parse_table_borders(b, self.theme));
            }
            if let Some(s) = pr.child("shd").and_then(|n| parse_shading(n, self.theme)) {
                default_shd = Some(s);
            }
            if let Some(w) = pr.child("tblW") {
                apply_w_width(w, &mut tbl_css);
            }
            if let Some(jc) = pr.child("jc").and_then(|n| attr_local(n, "val")) {
                match jc {
                    "center" => {
                        tbl_css.set("margin-left", "auto");
                        tbl_css.set("margin-right", "auto");
                    }
                    "right" | "end" => {
                        tbl_css.set("margin-left", "auto");
                    }
                    _ => {}
                }
            }
            if pr.child("bidiVisual").is_some_and(on_off) {
                tbl_css.set("direction", "rtl");
            }
        }
        if let Some(b) = &borders.top {
            tbl_css.set("border-top", b);
        }
        if let Some(b) = &borders.bottom {
            tbl_css.set("border-bottom", b);
        }
        if let Some(b) = &borders.left {
            tbl_css.set("border-left", b);
        }
        if let Some(b) = &borders.right {
            tbl_css.set("border-right", b);
        }

        let grid_cols: Vec<f32> = tbl
            .child("tblGrid")
            .into_iter()
            .flat_map(Node::elements)
            .filter(|n| n.matches("gridCol"))
            .filter_map(|n| attr_local(n, "w")?.parse::<f32>().ok())
            .map(twips_to_pt)
            .take(super::MAX_COLS)
            .collect();

        // Two-pass vertical merge resolution (`w:vMerge`).
        let rows: Vec<Node<'_>> = tbl
            .elements()
            .filter(|n| n.matches("tr"))
            .take(super::MAX_ROWS)
            .collect();
        let mut cell_matrix: Vec<Vec<TableCellPlan<'_>>> = Vec::with_capacity(rows.len());
        let mut active_vmerge: HashMap<usize, (usize, usize)> = HashMap::new();

        for (r_idx, &row) in rows.iter().enumerate() {
            let mut row_cells = Vec::new();
            let mut col = 0_usize;
            for tc in row.elements().filter(|n| n.matches("tc")) {
                let tc_pr = tc.child("tcPr");
                let colspan = tc_pr
                    .and_then(|p| p.child("gridSpan"))
                    .and_then(|g| attr_local(g, "val"))
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, super::MAX_COLS);
                let vmerge = tc_pr.and_then(|p| p.child("vMerge")).map(|m| {
                    attr_local(m, "val").is_some_and(|v| v.eq_ignore_ascii_case("restart"))
                });
                match vmerge {
                    Some(false) => {
                        // Continuation cell: extend the originating cell's rowspan.
                        if let Some(&(origin_r, origin_c)) = active_vmerge.get(&col)
                            && let Some(cell) = cell_matrix
                                .get_mut(origin_r)
                                .and_then(|r| r.get_mut(origin_c))
                        {
                            cell.rowspan += 1;
                        }
                    }
                    Some(true) => {
                        let cell_idx = row_cells.len();
                        for c in col..col + colspan {
                            active_vmerge.insert(c, (r_idx, cell_idx));
                        }
                        row_cells.push(TableCellPlan {
                            node: tc,
                            colspan,
                            rowspan: 1,
                        });
                    }
                    None => {
                        for c in col..col + colspan {
                            active_vmerge.remove(&c);
                        }
                        row_cells.push(TableCellPlan {
                            node: tc,
                            colspan,
                            rowspan: 1,
                        });
                    }
                }
                col += colspan;
            }
            cell_matrix.push(row_cells);
        }

        let _ = write!(out, "<table{}>", tbl_css.attribute());
        if !grid_cols.is_empty() {
            out.push_str("<colgroup>");
            for w in &grid_cols {
                let _ = write!(out, "<col style=\"width:{};\"/>", Pt(*w));
            }
            out.push_str("</colgroup>");
        }

        let header_count = rows
            .iter()
            .take_while(|row| {
                row.child("trPr")
                    .and_then(|p| p.child("tblHeader"))
                    .is_some_and(on_off)
            })
            .count();

        for (r_idx, (row, cells)) in rows.iter().zip(cell_matrix).enumerate() {
            if r_idx == 0 && header_count > 0 {
                out.push_str("<thead>");
            }
            if r_idx == header_count {
                if header_count > 0 {
                    out.push_str("</thead>");
                }
                out.push_str("<tbody>");
            }
            let mut tr_css = Css::default();
            if let Some(tr_pr) = row.child("trPr") {
                if tr_pr.child("cantSplit").is_some_and(on_off) {
                    tr_css.set("break-inside", "avoid");
                }
                if let Some(h) = tr_pr
                    .child("trHeight")
                    .and_then(|n| attr_local(n, "val"))
                    .and_then(|v| v.parse::<f32>().ok())
                    .filter(|&v| v > 0.0)
                {
                    tr_css.set("height", Pt(twips_to_pt(h)));
                }
            }
            let _ = write!(out, "<tr{}>", tr_css.attribute());
            let cell_tag = if r_idx < header_count { "th" } else { "td" };

            for cell in cells {
                let mut td_css = Css::default();
                if let Some(b) = &borders.inside_h {
                    td_css.set("border-top", b);
                    td_css.set("border-bottom", b);
                }
                if let Some(b) = &borders.inside_v {
                    td_css.set("border-left", b);
                    td_css.set("border-right", b);
                }
                if let Some(bg) = &default_shd {
                    td_css.set("background-color", bg);
                }
                if let Some(tc_pr) = cell.node.child("tcPr") {
                    if let Some(w) = tc_pr.child("tcW") {
                        apply_w_width(w, &mut td_css);
                    }
                    if let Some(shd) = tc_pr
                        .child("shd")
                        .and_then(|n| parse_shading(n, self.theme))
                    {
                        td_css.set("background-color", shd);
                    }
                    if let Some(va) = tc_pr.child("vAlign").and_then(|n| attr_local(n, "val")) {
                        let mapped = match va {
                            "center" => "middle",
                            "bottom" => "bottom",
                            _ => "top",
                        };
                        td_css.set("vertical-align", mapped);
                    }
                    if let Some(cb) = tc_pr.child("tcBorders") {
                        let tb = parse_table_borders(cb, self.theme);
                        if let Some(b) = tb.top {
                            td_css.set("border-top", b);
                        }
                        if let Some(b) = tb.bottom {
                            td_css.set("border-bottom", b);
                        }
                        if let Some(b) = tb.left {
                            td_css.set("border-left", b);
                        }
                        if let Some(b) = tb.right {
                            td_css.set("border-right", b);
                        }
                    }
                }
                let _ = write!(out, "<{cell_tag}");
                if cell.colspan > 1 {
                    let _ = write!(out, " colspan=\"{}\"", cell.colspan);
                }
                if cell.rowspan > 1 {
                    let _ = write!(out, " rowspan=\"{}\"", cell.rowspan);
                }
                out.push_str(&td_css.attribute());
                out.push('>');
                for child in cell.node.elements() {
                    if !child.matches("tcPr") {
                        self.render_block(child, path, out, depth + 1);
                    }
                }
                let _ = write!(out, "</{cell_tag}>");
            }
            out.push_str("</tr>");
        }
        if header_count > 0 && header_count == rows.len() {
            out.push_str("</thead>");
        } else if !rows.is_empty() {
            out.push_str("</tbody>");
        }
        out.push_str("</table>");
    }
}

struct TableCellPlan<'doc> {
    node: Node<'doc>,
    colspan: usize,
    rowspan: usize,
}

#[derive(Default)]
struct FieldState {
    depth: usize,
    in_result: bool,
    instr: String,
    link_open: bool,
    in_deleted: bool,
}

fn apply_w_width(node: Node<'_>, css: &mut Css) {
    let Some(val) = attr_local(node, "w").and_then(|v| v.parse::<f32>().ok()) else {
        return;
    };
    match attr_local(node, "type").unwrap_or("dxa") {
        "pct" if val > 0.0 => css.set("width", format!("{:.2}%", val / 50.0)),
        "dxa" if val > 0.0 => css.set("width", Pt(twips_to_pt(val))),
        _ => {}
    }
}

fn record_note_ref(used: &mut Vec<String>, id: &str) -> usize {
    if let Some(pos) = used.iter().position(|existing| existing == id) {
        return pos + 1;
    }
    used.push(id.to_owned());
    used.len()
}

/// Parses a Word field instruction such as `HYPERLINK "https://..."` or `HYPERLINK \l "bm"`.
fn parse_field_hyperlink(instr: &str, bookmarks: &HashMap<String, String>) -> Option<String> {
    let trimmed = instr.trim();
    let rest = if let Some(r) = strip_prefix_ci(trimmed, "HYPERLINK") {
        r.trim()
    } else {
        let r = strip_prefix_ci(trimmed, "PAGEREF").or_else(|| strip_prefix_ci(trimmed, "REF"))?;
        let target = first_field_arg(r.trim())?;
        return Some(
            bookmarks
                .get(&target)
                .cloned()
                .unwrap_or_else(|| format!("#{}", identifier("bm-", &target))),
        );
    };

    if let Some(after_l) = rest.strip_prefix("\\l") {
        let target = first_field_arg(after_l.trim())?;
        return Some(
            bookmarks
                .get(&target)
                .cloned()
                .unwrap_or_else(|| format!("#{}", identifier("bm-", &target))),
        );
    }
    first_field_arg(rest)
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| text.get(prefix.len()..))
        .flatten()
}

fn first_field_arg(text: &str) -> Option<String> {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix('"') {
        let end = rest.find('"')?;
        return Some(rest[..end].to_owned());
    }
    let token = text.split_whitespace().next()?;
    (!token.is_empty()).then(|| token.to_owned())
}

#[cfg(test)]
mod tests {
    use super::super::super::package::testing::zip;
    use super::*;

    fn sample_docx() -> Arc<[u8]> {
        let rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
            <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" Target="docProps/core.xml"/>
        </Relationships>"#;
        let doc_rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rIdS" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
            <Relationship Id="rIdN" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/>
            <Relationship Id="rIdF" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footnotes" Target="footnotes.xml"/>
            <Relationship Id="rIdH" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/header" Target="header1.xml"/>
            <Relationship Id="rIdT" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/>
        </Relationships>"#;
        let core = br#"<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/">
            <dc:title>Report</dc:title><dc:creator>Ada</dc:creator><dc:language>en</dc:language>
        </cp:coreProperties>"#;
        let styles = br#"<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="Heading 1"/><w:pPr><w:outlineLvl w:val="0"/></w:pPr><w:rPr><w:b/><w:sz w:val="32"/></w:rPr></w:style>
            <w:style w:type="paragraph" w:styleId="SubHead"><w:basedOn w:val="Heading1"/><w:rPr><w:i/></w:rPr></w:style>
        </w:styles>"#;
        let numbering = br#"<w:numbering xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl></w:abstractNum>
            <w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>
        </w:numbering>"#;
        let footnotes = br#"<w:footnotes xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:footnote w:id="1"><w:p><w:r><w:t>Note body.</w:t></w:r></w:p></w:footnote>
        </w:footnotes>"#;
        let header =
            br#"<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:p><w:r><w:t>Page </w:t></w:r><w:fldSimple w:instr=" PAGE "/></w:p>
        </w:hdr>"#;
        let theme = br#"<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
            <a:themeElements><a:clrScheme name="Office"><a:accent1><a:srgbClr val="112233"/></a:accent1></a:clrScheme></a:themeElements>
        </a:theme>"#;
        let document = br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
            xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math">
            <w:body>
              <w:p><w:pPr><w:pStyle w:val="SubHead"/></w:pPr><w:bookmarkStart w:id="0" w:name="intro"/><w:r><w:t>Intro</w:t></w:r></w:p>
              <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr>
                <w:r><w:t>Item </w:t></w:r>
                <w:ins w:id="1"><w:r><w:t>added</w:t></w:r></w:ins>
                <w:del w:id="2"><w:r><w:delText>removed</w:delText></w:r></w:del>
                <w:r><w:footnoteReference w:id="1"/></w:r>
              </w:p>
              <w:p><m:oMath><m:f><m:num><m:r><m:t>a</m:t></m:r></m:num><m:den><m:r><m:t>b</m:t></m:r></m:den></m:f></m:oMath></w:p>
              <w:tbl>
                <w:tr><w:tc><w:tcPr><w:vMerge w:val="restart"/><w:gridSpan w:val="2"/></w:tcPr><w:p><w:r><w:t>Merged</w:t></w:r></w:p></w:tc></w:tr>
                <w:tr><w:tc><w:tcPr><w:vMerge/></w:tcPr><w:p/></w:tc><w:tc><w:p><w:r><w:t>B2</w:t></w:r></w:p></w:tc></w:tr>
              </w:tbl>
              <w:sectPr><w:headerReference w:type="default" r:id="rIdH"/><w:pgSz w:w="12240" w:h="15840"/></w:sectPr>
            </w:body>
        </w:document>"#;

        zip(&[
            ("_rels/.rels", rels),
            ("docProps/core.xml", core),
            ("word/_rels/document.xml.rels", doc_rels),
            ("word/styles.xml", styles),
            ("word/numbering.xml", numbering),
            ("word/footnotes.xml", footnotes),
            ("word/header1.xml", header),
            ("word/theme/theme1.xml", theme),
            ("word/document.xml", document),
        ])
    }

    #[test]
    fn docx_opens_with_metadata_outline_and_tracked_changes() {
        let data = sample_docx();
        let doc = open(Arc::clone(&data), &OpenOptions::default()).expect("opens DOCX");
        assert_eq!(doc.format(), DocumentFormat::Docx);
        assert_eq!(doc.metadata(MetadataKey::Title).as_deref(), Some("Report"));
        assert_eq!(doc.metadata(MetadataKey::Author).as_deref(), Some("Ada"));
        let outline = doc.outline();
        assert_eq!(outline.len(), 1);
        assert_eq!(outline[0].title, "Intro");

        let shown = open_with(
            data,
            &DocxOptions {
                tracked_changes: TrackedChanges::Show,
            },
            &OpenOptions::default(),
        )
        .expect("opens with tracked changes shown");
        assert_eq!(shown.format(), DocumentFormat::Docx);
    }

    #[test]
    fn field_hyperlink_parses_external_and_bookmark_targets() {
        let mut bm = HashMap::new();
        bm.insert("sec1".to_owned(), "/text/sec0.xhtml#bm-sec1".to_owned());
        assert_eq!(
            parse_field_hyperlink(" HYPERLINK \"https://example.org\" ", &bm).as_deref(),
            Some("https://example.org")
        );
        assert_eq!(
            parse_field_hyperlink("HYPERLINK \\l \"sec1\"", &bm).as_deref(),
            Some("/text/sec0.xhtml#bm-sec1")
        );
    }
}
