//! Microsoft Word (`DOCX`, `ECMA-376` `WordprocessingML`).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_core::xml::{Document, Node, escape_attribute};
use rupdf_display::{MetadataKey, PagedDocument};

use super::super::markup::{
    self, Css, Pt, address, font_family, identifier, length, push_text, squeeze,
};
use super::super::math::omml_to_mathml;
use super::super::package::{Package, Relationships, related};
use super::{
    MAX_DEPTH, Theme, alpha_label, apply_shade, apply_tint, attr_local, attr_rel_id, emu_to_pt,
    format_rgb, half_pt, ooxml_metadata, parse_hex_rgb, roman, twips_to_pt,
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
span.tab-leader { display: inline-block; min-width: 28pt; margin: 0 3pt; }
a.note-ref { text-decoration: none; }
header.docx-header { border-bottom: 0.5pt solid #d0d0d0; margin-bottom: 10pt; padding-bottom: 4pt; font-size: 9.5pt; color: #444; }
footer.docx-footer { border-top: 0.5pt solid #d0d0d0; margin-top: 12pt; padding-top: 4pt; font-size: 9.5pt; color: #444; }
div.notes-section { border-top: 0.75pt solid #888; margin-top: 12pt; padding-top: 6pt; font-size: 9.5pt; }";

/// Opens a `DOCX` document using [`OpenOptions::office`] settings.
///
/// # Errors
///
/// Returns [`ReflowError::Encrypted`] for password-protected packages,
/// [`ReflowError::Unsupported`] for pre-2007 binary `.doc` files, or
/// [`ReflowError::Corrupt`] if `word/document.xml` is missing or unreadable.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let tracked_changes = match options.office.tracked_changes {
        crate::TrackedChanges::Accept => TrackedChanges::Accept,
        crate::TrackedChanges::Reject => TrackedChanges::Reject,
        crate::TrackedChanges::ShowMarkup => TrackedChanges::Show,
    };
    open_with(data, &DocxOptions { tracked_changes }, options)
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

    let settings_path = related(&rels, "settings").unwrap_or("word/settings.xml");
    let doc_settings = DocSettings::read(&package, settings_path);

    let footnotes = read_notes(
        &package,
        related(&rels, "footnotes").or(Some("word/footnotes.xml")),
        "footnote",
    );
    let endnotes = read_notes(
        &package,
        related(&rels, "endnotes").or(Some("word/endnotes.xml")),
        "endnote",
    );
    let comments = read_notes(
        &package,
        related(&rels, "comments").or(Some("word/comments.xml")),
        "comment",
    );
    let include_comments = options.office.include_comments && comments.doc.is_some();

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

    // Flatten top-level structural wrappers (`w:customXml`, `w:sdt`, `w:smartTag`,
    // `mc:AlternateContent`) so section breaks inside wrapped paragraphs split cleanly.
    let mut flat_body_nodes: Vec<Node<'_>> = Vec::new();
    flatten_body_wrappers(body, &mut flat_body_nodes, 0);

    let body_sect = body.child("sectPr");
    let mut raw_sections: Vec<(Vec<Node<'_>>, Option<Node<'_>>)> = Vec::new();
    let mut current: Vec<Node<'_>> = Vec::new();
    for child in flat_body_nodes {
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
            raw_sections.push((std::mem::take(&mut current), Some(sect)));
        }
    }
    if !current.is_empty() || raw_sections.is_empty() {
        raw_sections.push((current, body_sect));
    }

    // Resolve section header/footer inheritance, page numbering, and continuous section grouping.
    let chapter_plans = plan_chapters(&raw_sections, &rels);

    // Collect bookmark names -> chapter path so cross-section internal links work.
    let mut bookmarks: HashMap<String, String> = HashMap::new();
    for (chap_idx, plan) in chapter_plans.iter().enumerate() {
        let path = format!("text/sec{chap_idx}.xhtml");
        for seg in &plan.segments {
            for &node in &seg.nodes {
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
    }

    let mut counters = ListCounters::default();
    let mut used_footnotes: Vec<String> = Vec::new();
    let mut section_footnotes: Vec<(String, usize)> = Vec::new();
    let mut used_endnotes: Vec<String> = Vec::new();
    let mut used_comments: Vec<String> = Vec::new();
    let mut toc: Vec<TocEntry> = Vec::new();
    let mut heading_id = 0_usize;
    let mut chapters: Vec<Chapter> = Vec::with_capacity(chapter_plans.len() + 1);

    let total_estimated_pages = chapter_plans.len().max(1);

    let mut ctx = RenderCtx {
        package: &package,
        rels: &rels,
        theme: &theme,
        styles: &styles,
        numbering: &numbering,
        bookmarks: &bookmarks,
        tracked: docx_options.tracked_changes,
        include_comments,
        in_deleted_block: false,
        cell_override: None,
        page_fields: None,
        counters: &mut counters,
        used_footnotes: &mut used_footnotes,
        section_footnotes: &mut section_footnotes,
        used_endnotes: &mut used_endnotes,
        used_comments: &mut used_comments,
        toc: &mut toc,
        heading_id: &mut heading_id,
        blocks_left: MAX_BLOCKS,
    };

    for (chap_idx, plan) in chapter_plans.into_iter().enumerate() {
        let path = format!("text/sec{chap_idx}.xhtml");
        let page_fields = PageFieldInfo {
            page_num: plan.page_start,
            total_pages: total_estimated_pages.max(plan.page_start),
            num_fmt: plan.pg_num_fmt.clone(),
        };

        let active_first_header = if plan.title_pg {
            plan.hf.header_first.as_deref()
        } else {
            plan.hf.header_default.as_deref()
        };
        let active_first_footer = if plan.title_pg {
            plan.hf.footer_first.as_deref()
        } else {
            plan.hf.footer_default.as_deref()
        };

        let mut html_body = String::new();
        let mut rendered_rich_header = false;
        if let Some(hdr_path) = active_first_header {
            let hdr_html = render_header_footer_rich(&mut ctx, hdr_path, &path, &page_fields);
            if !hdr_html.is_empty() {
                let _ = write!(
                    html_body,
                    "<header class=\"docx-header\">{hdr_html}</header>"
                );
                rendered_rich_header = true;
            }
        }

        ctx.page_fields = Some(page_fields.clone());
        for seg in &plan.segments {
            if let Some((col_num, col_gap, col_sep)) = seg.columns {
                let mut col_css = Css::default();
                col_css.set("column-count", col_num);
                col_css.set("column-gap", Pt(col_gap));
                if col_sep {
                    col_css.set("column-rule", "0.5pt solid #888888");
                }
                let _ = write!(
                    html_body,
                    "<div class=\"sect-cols\"{}>",
                    col_css.attribute()
                );
                for &node in &seg.nodes {
                    ctx.render_block(node, &path, &mut html_body, 0);
                }
                html_body.push_str("</div>");
            } else {
                for &node in &seg.nodes {
                    ctx.render_block(node, &path, &mut html_body, 0);
                }
            }
        }
        ctx.page_fields = None;

        let mut rendered_rich_footer = false;
        if let Some(ftr_path) = active_first_footer {
            let ftr_html = render_header_footer_rich(&mut ctx, ftr_path, &path, &page_fields);
            if !ftr_html.is_empty() {
                let _ = write!(
                    html_body,
                    "<footer class=\"docx-footer\">{ftr_html}</footer>"
                );
                rendered_rich_footer = true;
            }
        }

        let sec_fns = std::mem::take(ctx.section_footnotes);
        if !sec_fns.is_empty() {
            render_section_footnotes(&mut ctx, &footnotes, &sec_fns, &path, &mut html_body);
        }

        let page_css = build_chapter_page_css(
            &package,
            &plan,
            &doc_settings,
            rendered_rich_header,
            rendered_rich_footer,
        );
        let body_attr = if plan.is_rtl { " dir=\"rtl\"" } else { "" };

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

    // Append endnotes and (when enabled) comments as a dedicated notes chapter; cited footnotes
    // are placed at the bottom of the citing page within each section chapter.
    if let Some(notes_chapter) =
        build_notes_chapter(&mut ctx, &endnotes, &comments, title, language)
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

fn flatten_body_wrappers<'doc>(parent: Node<'doc>, out: &mut Vec<Node<'doc>>, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    for child in parent.elements() {
        match child.local_name() {
            "customXml" => {
                for sub in child.elements() {
                    if !sub.matches("customXmlPr") {
                        flatten_single_body_node(sub, out, depth + 1);
                    }
                }
            }
            "sdt" => {
                if let Some(content) = child.child("sdtContent") {
                    flatten_body_wrappers(content, out, depth + 1);
                }
            }
            "smartTag" => {
                for sub in child.elements() {
                    if !sub.matches("smartTagPr") {
                        flatten_single_body_node(sub, out, depth + 1);
                    }
                }
            }
            "AlternateContent" => {
                if let Some(branch) = choose_docx_mc_branch(child) {
                    flatten_body_wrappers(branch, out, depth + 1);
                }
            }
            _ => out.push(child),
        }
    }
}

fn flatten_single_body_node<'doc>(node: Node<'doc>, out: &mut Vec<Node<'doc>>, depth: usize) {
    match node.local_name() {
        "customXml" | "sdt" | "smartTag" | "AlternateContent" => {
            if node.matches("sdt") {
                if let Some(c) = node.child("sdtContent") {
                    flatten_body_wrappers(c, out, depth + 1);
                }
            } else if node.matches("AlternateContent") {
                if let Some(b) = choose_docx_mc_branch(node) {
                    flatten_body_wrappers(b, out, depth + 1);
                }
            } else {
                flatten_body_wrappers(node, out, depth + 1);
            }
        }
        _ => out.push(node),
    }
}

fn choose_docx_mc_branch(ac: Node<'_>) -> Option<Node<'_>> {
    let choice = ac.child("Choice");
    let fallback = ac.child("Fallback");
    if let Some(ch) = choice {
        let has_unsupported = ch.find_all("graphicData").any(|gd| {
            let uri = attr_local(gd, "uri").unwrap_or_default();
            uri.contains("/diagram")
                || uri.contains("/model3d")
                || uri.contains("/activeX")
                || uri.contains("/ink")
        });
        let has_supported = ch.find("txbxContent").is_some()
            || ch.find("blip").is_some()
            || ch.find("wsp").is_some()
            || ch.find("wgp").is_some()
            || ch.find("imagedata").is_some()
            || ch.child("p").is_some()
            || ch.child("tbl").is_some()
            || ch.child("r").is_some();
        if has_supported && (!has_unsupported || fallback.is_none()) {
            return Some(ch);
        }
    }
    fallback.or(choice)
}

#[derive(Debug, Default)]
struct DocSettings {
    even_and_odd_headers: bool,
}

impl DocSettings {
    fn read(package: &Package, path: &str) -> Self {
        let Some(doc) = package.xml(path) else {
            return Self::default();
        };
        let Some(root) = doc.root() else {
            return Self::default();
        };
        let even_and_odd_headers = root.child("evenAndOddHeaders").is_some_and(on_off);
        Self {
            even_and_odd_headers,
        }
    }
}

// ---------------------------------------------------------------------------
// Styles, Tab Stops & Conditional Table Styles (`REF-06`, `REF-17`)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabLeader {
    None,
    Dot,
    Hyphen,
    Underscore,
}

#[derive(Debug, Clone, Copy)]
struct TabStop {
    align: &'static str,
    pos_pt: f32,
    leader: TabLeader,
    is_clear: bool,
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
    tabs: Vec<TabStop>,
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
        for &tab in &child.tabs {
            if tab.is_clear {
                self.tabs
                    .retain(|existing| (existing.pos_pt - tab.pos_pt).abs() > 0.5);
            } else if let Some(slot) = self
                .tabs
                .iter_mut()
                .find(|e| (e.pos_pt - tab.pos_pt).abs() <= 0.5)
            {
                *slot = tab;
            } else {
                self.tabs.push(tab);
            }
        }
        self.tabs.sort_by(|a, b| {
            a.pos_pt
                .partial_cmp(&b.pos_pt)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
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
struct TableCondStyle {
    para: ParaStyle,
    run: RunStyle,
    shading: Option<String>,
    borders: TableBorders,
    valign: Option<&'static str>,
}

impl TableCondStyle {
    fn merge_from(&mut self, child: &Self) {
        self.para.merge_from(&child.para);
        self.run.merge_from(&child.run);
        if child.shading.is_some() {
            self.shading.clone_from(&child.shading);
        }
        self.borders.merge_from(&child.borders);
        if child.valign.is_some() {
            self.valign = child.valign;
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ResolvedTableStyle {
    borders: TableBorders,
    shading: Option<String>,
    base_para: ParaStyle,
    base_run: RunStyle,
    row_band_size: usize,
    col_band_size: usize,
    conds: HashMap<String, TableCondStyle>,
}

#[derive(Debug, Clone, Default)]
struct StyleDef {
    based_on: Option<String>,
    para: ParaStyle,
    run: RunStyle,
    table_borders: TableBorders,
    table_shading: Option<String>,
    row_band_size: Option<usize>,
    col_band_size: Option<usize>,
    table_conds: HashMap<String, TableCondStyle>,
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

            let tbl_pr = node.child("tblPr");
            let tc_pr = node.child("tcPr");
            let mut table_borders = tbl_pr
                .and_then(|t| t.child("tblBorders"))
                .map(|b| parse_table_borders(b, theme))
                .unwrap_or_default();
            if let Some(tcb) = tc_pr.and_then(|t| t.child("tcBorders")) {
                table_borders.merge_from(&parse_table_borders(tcb, theme));
            }
            let table_shading = tc_pr
                .and_then(|t| t.child("shd"))
                .or_else(|| tbl_pr.and_then(|t| t.child("shd")))
                .and_then(|s| parse_shading(s, theme));
            let row_band_size = tbl_pr
                .and_then(|t| t.child("tblStyleRowBandSize"))
                .and_then(|n| attr_local(n, "val")?.parse::<usize>().ok())
                .filter(|&v| v > 0);
            let col_band_size = tbl_pr
                .and_then(|t| t.child("tblStyleColBandSize"))
                .and_then(|n| attr_local(n, "val")?.parse::<usize>().ok())
                .filter(|&v| v > 0);

            let mut table_conds = HashMap::new();
            for cond in node.elements().filter(|n| n.matches("tblStylePr")) {
                let Some(cond_type) = attr_local(cond, "type") else {
                    continue;
                };
                table_conds.insert(cond_type.to_owned(), parse_table_cond(cond, theme));
            }

            styles.by_id.insert(
                id.to_owned(),
                StyleDef {
                    based_on,
                    para,
                    run,
                    table_borders,
                    table_shading,
                    row_band_size,
                    col_band_size,
                    table_conds,
                },
            );
        }
        styles
    }

    /// Walks `basedOn` parents (root first) without looping.
    fn chain<'a>(&'a self, start: &'a str) -> Vec<&'a StyleDef> {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut current_id = Some(start);
        for _ in 0..MAX_STYLE_CHAIN {
            let Some(id) = current_id else {
                break;
            };
            if !seen.insert(id) {
                break;
            }
            let Some(def) = self.by_id.get(id) else {
                break;
            };
            chain.push(def);
            current_id = def.based_on.as_deref();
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

    fn resolve_table(&self, style_id: Option<&str>) -> ResolvedTableStyle {
        let mut out = ResolvedTableStyle {
            row_band_size: 1,
            col_band_size: 1,
            ..ResolvedTableStyle::default()
        };
        if let Some(id) = style_id {
            for def in self.chain(id) {
                out.borders.merge_from(&def.table_borders);
                if def.table_shading.is_some() {
                    out.shading.clone_from(&def.table_shading);
                }
                out.base_para.merge_from(&def.para);
                out.base_run.merge_from(&def.run);
                if let Some(rbs) = def.row_band_size {
                    out.row_band_size = rbs;
                }
                if let Some(cbs) = def.col_band_size {
                    out.col_band_size = cbs;
                }
                for (k, v) in &def.table_conds {
                    out.conds.entry(k.clone()).or_default().merge_from(v);
                }
            }
        }
        out
    }
}

fn parse_table_cond(node: Node<'_>, theme: &Theme) -> TableCondStyle {
    let para = node
        .child("pPr")
        .map(|p| parse_ppr(p, theme))
        .unwrap_or_default();
    let run = node
        .child("rPr")
        .map(|r| parse_rpr(r, theme))
        .unwrap_or_default();
    let tc_pr = node.child("tcPr");
    let tbl_pr = node.child("tblPr");
    let shading = tc_pr
        .and_then(|t| t.child("shd"))
        .or_else(|| tbl_pr.and_then(|t| t.child("shd")))
        .and_then(|s| parse_shading(s, theme));
    let mut borders = tbl_pr
        .and_then(|t| t.child("tblBorders"))
        .map(|b| parse_table_borders(b, theme))
        .unwrap_or_default();
    if let Some(tcb) = tc_pr.and_then(|t| t.child("tcBorders")) {
        borders.merge_from(&parse_table_borders(tcb, theme));
    }
    let valign = tc_pr
        .and_then(|t| t.child("vAlign"))
        .and_then(|n| attr_local(n, "val"))
        .map(|va| match va {
            "center" => "middle",
            "bottom" => "bottom",
            _ => "top",
        });
    TableCondStyle {
        para,
        run,
        shading,
        borders,
        valign,
    }
}

#[derive(Debug, Clone, Copy)]
struct TableLook {
    first_row: bool,
    last_row: bool,
    first_col: bool,
    last_col: bool,
    h_band: bool,
    v_band: bool,
}

impl Default for TableLook {
    fn default() -> Self {
        Self {
            first_row: true,
            last_row: false,
            first_col: true,
            last_col: false,
            h_band: true,
            v_band: false,
        }
    }
}

impl TableLook {
    fn from_tbl_pr(tbl_pr: Option<Node<'_>>) -> Self {
        let Some(look) = tbl_pr.and_then(|p| p.child("tblLook")) else {
            return Self::default();
        };
        let mut first_row = false;
        let mut last_row = false;
        let mut first_col = false;
        let mut last_col = false;
        let mut no_h_band = false;
        let mut no_v_band = true;

        if let Some(mask) = attr_local(look, "val").and_then(|v| u16::from_str_radix(v, 16).ok()) {
            first_row = (mask & 0x0020) != 0;
            last_row = (mask & 0x0040) != 0;
            first_col = (mask & 0x0080) != 0;
            last_col = (mask & 0x0100) != 0;
            no_h_band = (mask & 0x0200) != 0;
            no_v_band = (mask & 0x0400) != 0;
        }
        let flag = |attr: &str, cur: &mut bool| {
            if let Some(v) = attr_local(look, attr) {
                *cur = v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on");
            }
        };
        flag("firstRow", &mut first_row);
        flag("lastRow", &mut last_row);
        flag("firstColumn", &mut first_col);
        flag("lastColumn", &mut last_col);
        flag("noHBand", &mut no_h_band);
        flag("noVBand", &mut no_v_band);

        Self {
            first_row,
            last_row,
            first_col,
            last_col,
            h_band: !no_h_band,
            v_band: !no_v_band,
        }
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

fn parse_tab_leader(val: Option<&str>) -> TabLeader {
    match val {
        Some("dot" | "middleDot" | "heavy") => TabLeader::Dot,
        Some("hyphen") => TabLeader::Hyphen,
        Some("underscore") => TabLeader::Underscore,
        _ => TabLeader::None,
    }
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
    if let Some(tabs) = ppr.child("tabs") {
        for tab in tabs.elements().filter(|n| n.matches("tab")) {
            let val = attr_local(tab, "val").unwrap_or("left");
            if val == "bar" {
                continue;
            }
            let pos_pt = attr_local(tab, "pos")
                .and_then(|v| v.parse::<f32>().ok())
                .map_or(0.0, twips_to_pt);
            let is_clear = val == "clear";
            let align = match val {
                "right" | "end" => "right",
                "center" => "center",
                "decimal" | "num" => "decimal",
                _ => "left",
            };
            let leader = parse_tab_leader(attr_local(tab, "leader"));
            style.tabs.push(TabStop {
                align,
                pos_pt,
                leader,
                is_clear,
            });
        }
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
        "numberInDash" => format!("- {n} -"),
        "none" => String::new(),
        _ => n.to_string(),
    }
}

fn css_counter_style(fmt: &str) -> &'static str {
    match fmt {
        "lowerRoman" => "lower-roman",
        "upperRoman" => "upper-roman",
        "lowerLetter" => "lower-alpha",
        "upperLetter" => "upper-alpha",
        "decimalZero" => "decimal-leading-zero",
        _ => "decimal",
    }
}

// ---------------------------------------------------------------------------
// Section Inheritance, Continuous Sections & Rich Headers/Footers (`REF-05`, `REF-06`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct InheritedHf {
    header_default: Option<String>,
    header_first: Option<String>,
    header_even: Option<String>,
    footer_default: Option<String>,
    footer_first: Option<String>,
    footer_even: Option<String>,
}

impl InheritedHf {
    fn update_from(&mut self, sect: Node<'_>, rels: &Relationships) {
        for child in sect.elements() {
            let is_header = child.matches("headerReference");
            let is_footer = child.matches("footerReference");
            if !is_header && !is_footer {
                continue;
            }
            let kind = attr_local(child, "type").unwrap_or("default");
            let Some(rid) = attr_rel_id(child) else {
                continue;
            };
            let Some(rel) = rels.get(rid) else {
                continue;
            };
            if rel.is_external {
                continue;
            }
            let target = Some(rel.target.clone());
            match (is_header, kind) {
                (true, "first") => self.header_first = target,
                (true, "even") => self.header_even = target,
                (true, _) => self.header_default = target,
                (false, "first") => self.footer_first = target,
                (false, "even") => self.footer_even = target,
                (false, _) => self.footer_default = target,
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PageBoxGeom {
    width: f32,
    height: f32,
    top: f32,
    right: f32,
    bottom: f32,
    left: f32,
}

impl Default for PageBoxGeom {
    fn default() -> Self {
        Self {
            width: 612.0,
            height: 792.0,
            top: 72.0,
            right: 72.0,
            bottom: 72.0,
            left: 72.0,
        }
    }
}

impl PageBoxGeom {
    fn from_sect(sect: Option<Node<'_>>) -> Self {
        let mut g = Self::default();
        let Some(sect) = sect else {
            return g;
        };
        if let Some(pg_sz) = sect.child("pgSz") {
            if let Some(w) = attr_local(pg_sz, "w").and_then(|v| v.parse::<f32>().ok()) {
                g.width = twips_to_pt(w).clamp(72.0, 14_400.0);
            }
            if let Some(h) = attr_local(pg_sz, "h").and_then(|v| v.parse::<f32>().ok()) {
                g.height = twips_to_pt(h).clamp(72.0, 14_400.0);
            }
            if attr_local(pg_sz, "orient") == Some("landscape") && g.width < g.height {
                std::mem::swap(&mut g.width, &mut g.height);
            }
        }
        if let Some(pg_mar) = sect.child("pgMar") {
            let get = |name| {
                attr_local(pg_mar, name)
                    .and_then(|v| v.parse::<f32>().ok())
                    .map(|v| twips_to_pt(v).clamp(0.0, 400.0))
            };
            if let Some(v) = get("top") {
                g.top = v;
            }
            if let Some(v) = get("right") {
                g.right = v;
            }
            if let Some(v) = get("bottom") {
                g.bottom = v;
            }
            if let Some(v) = get("left") {
                g.left = v;
            }
        }
        g
    }

    fn same_dimensions(self, other: Self) -> bool {
        (self.width - other.width).abs() < 1.0 && (self.height - other.height).abs() < 1.0
    }
}

struct SectionSegment<'doc> {
    nodes: Vec<Node<'doc>>,
    /// `(num_cols, gap_pt, has_separator)` when `num_cols >= 2`.
    columns: Option<(usize, f32, bool)>,
}

struct ChapterPlan<'doc> {
    segments: Vec<SectionSegment<'doc>>,
    geom: PageBoxGeom,
    hf: InheritedHf,
    title_pg: bool,
    is_rtl: bool,
    break_kind: Option<String>,
    page_start: usize,
    pg_num_fmt: String,
}

fn parse_section_cols(sect: Option<Node<'_>>) -> Option<(usize, f32, bool)> {
    let cols = sect?.child("cols")?;
    let num = attr_local(cols, "num")
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| (2..=6).contains(&n))?;
    let gap = attr_local(cols, "space")
        .and_then(|v| v.parse::<f32>().ok())
        .map_or(18.0, twips_to_pt)
        .clamp(0.0, 144.0);
    let sep = cols
        .attr("w:sep")
        .or_else(|| attr_local(cols, "sep"))
        .is_some_and(|v| {
            v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on")
        });
    Some((num, gap, sep))
}

fn sect_break_type(sect: Option<Node<'_>>) -> Option<&str> {
    sect?.child("type").and_then(|t| attr_local(t, "val"))
}

fn plan_chapters<'doc>(
    raw_sections: &[(Vec<Node<'doc>>, Option<Node<'doc>>)],
    rels: &Relationships,
) -> Vec<ChapterPlan<'doc>> {
    let mut running_hf = InheritedHf::default();
    let mut next_page_num = 1_usize;
    let mut running_fmt = String::from("decimal");
    let mut chapters: Vec<ChapterPlan<'doc>> = Vec::new();
    let mut prev_type: Option<&str> = None;

    for (idx, (nodes, sect_opt)) in raw_sections.iter().enumerate() {
        if let Some(sect) = *sect_opt {
            running_hf.update_from(sect, rels);
            if let Some(pg_num) = sect.child("pgNumType") {
                if let Some(fmt) = attr_local(pg_num, "fmt") {
                    running_fmt = fmt.to_owned();
                }
                if let Some(start) =
                    attr_local(pg_num, "start").and_then(|v| v.parse::<usize>().ok())
                {
                    next_page_num = start;
                }
            }
        }
        let this_type = sect_break_type(*sect_opt);
        let geom = PageBoxGeom::from_sect(*sect_opt);
        let columns = parse_section_cols(*sect_opt);
        let title_pg = sect_opt.is_some_and(|s| s.child("titlePg").is_some_and(on_off));
        let is_rtl = sect_opt.is_some_and(|s| s.child("bidi").is_some_and(on_off));

        let is_continuous = idx > 0
            && (this_type == Some("continuous")
                || (this_type.is_none()
                    && prev_type == Some("continuous")
                    && chapters
                        .last()
                        .is_some_and(|last| last.geom.same_dimensions(geom))));

        if is_continuous && let Some(last) = chapters.last_mut() {
            last.hf = running_hf.clone();
            last.title_pg |= title_pg;
            last.segments.push(SectionSegment {
                nodes: nodes.clone(),
                columns,
            });
        } else {
            let page_start = next_page_num;
            next_page_num = next_page_num.saturating_add(1);
            chapters.push(ChapterPlan {
                segments: vec![SectionSegment {
                    nodes: nodes.clone(),
                    columns,
                }],
                geom,
                hf: running_hf.clone(),
                title_pg,
                is_rtl,
                break_kind: this_type.map(str::to_owned),
                page_start,
                pg_num_fmt: running_fmt.clone(),
            });
        }
        prev_type = this_type;
    }
    chapters
}

#[derive(Debug, Clone)]
struct PageFieldInfo {
    page_num: usize,
    total_pages: usize,
    num_fmt: String,
}

fn render_header_footer_rich(
    ctx: &mut RenderCtx<'_>,
    part_path: &str,
    chapter_path: &str,
    page_fields: &PageFieldInfo,
) -> String {
    let Some(doc) = ctx.package.xml(part_path) else {
        return String::new();
    };
    let Some(root) = doc.root() else {
        return String::new();
    };
    let part_rels = ctx.package.relationships(part_path);
    let mut sub_ctx = ctx.with_rels(&part_rels);
    sub_ctx.page_fields = Some(page_fields.clone());
    let mut out = String::new();
    for child in root.elements() {
        // Skip empty trailing paragraphs in headers/footers unless they hold content.
        if child.matches("p") && is_visually_empty_hf_para(child) {
            continue;
        }
        sub_ctx.render_block(child, chapter_path, &mut out, 1);
    }
    let remaining = sub_ctx.blocks_left;
    ctx.blocks_left = remaining;
    out
}

fn is_visually_empty_hf_para(para: Node<'_>) -> bool {
    squeeze(&para.text()).is_empty()
        && para.find("drawing").is_none()
        && para.find("pict").is_none()
        && para.find("object").is_none()
        && para.find("fldSimple").is_none()
        && para.find("fldChar").is_none()
        && para.find("sym").is_none()
        && para.find("ptab").is_none()
        && para.child("pPr").and_then(|p| p.child("pBdr")).is_none()
}

fn build_chapter_page_css(
    package: &Package,
    plan: &ChapterPlan<'_>,
    settings: &DocSettings,
    rendered_rich_header: bool,
    rendered_rich_footer: bool,
) -> String {
    let g = plan.geom;
    let counter_fmt = css_counter_style(&plan.pg_num_fmt);
    let mut css = format!(
        "@page {{ size: {} {}; margin: {} {} {} {};",
        Pt(g.width),
        Pt(g.height),
        Pt(g.top),
        Pt(g.right),
        Pt(g.bottom),
        Pt(g.left)
    );

    if let Some(hdr) = &plan.hf.header_default
        && let Some(expr) = read_header_footer_content(package, hdr, counter_fmt)
    {
        let _ = write!(
            css,
            " @top-center {{ content: {expr}; font-size: 9pt; color: #555; }}"
        );
    }
    if let Some(ftr) = &plan.hf.footer_default
        && let Some(expr) = read_header_footer_content(package, ftr, counter_fmt)
    {
        let _ = write!(
            css,
            " @bottom-center {{ content: {expr}; font-size: 9pt; color: #555; }}"
        );
    }
    css.push_str(" }");

    // Suppress duplicate running margin boxes on page 1 where rich HTML header/footer is rendered,
    // or when `w:titlePg` specifies a blank first-page header/footer.
    let mut first_rule = String::new();
    if rendered_rich_header || plan.title_pg {
        first_rule.push_str(" @top-center { content: none; }");
    }
    if rendered_rich_footer || plan.title_pg {
        first_rule.push_str(" @bottom-center { content: none; }");
    }
    if !first_rule.is_empty() {
        let _ = write!(css, " @page :first {{{first_rule} }}");
    }

    if settings.even_and_odd_headers {
        let mut even_rule = String::new();
        if let Some(hdr) = &plan.hf.header_even {
            if let Some(expr) = read_header_footer_content(package, hdr, counter_fmt) {
                let _ = write!(
                    even_rule,
                    " @top-center {{ content: {expr}; font-size: 9pt; color: #555; }}"
                );
            } else {
                even_rule.push_str(" @top-center { content: none; }");
            }
        }
        if let Some(ftr) = &plan.hf.footer_even {
            if let Some(expr) = read_header_footer_content(package, ftr, counter_fmt) {
                let _ = write!(
                    even_rule,
                    " @bottom-center {{ content: {expr}; font-size: 9pt; color: #555; }}"
                );
            } else {
                even_rule.push_str(" @bottom-center { content: none; }");
            }
        }
        if !even_rule.is_empty() {
            let _ = write!(css, " @page :left {{{even_rule} }}");
        }
    }

    match plan.break_kind.as_deref() {
        Some("evenPage") => css.push_str(" body { break-before: left; }"),
        Some("oddPage") => css.push_str(" body { break-before: right; }"),
        _ => {}
    }

    css
}

/// Extracts a CSS `content` expression from a header or footer XML part for running pages 2+,
/// mapping `PAGE` and `NUMPAGES` fields to formatted CSS `counter(page, ...)` / `counter(pages, ...)`.
fn read_header_footer_content(
    package: &Package,
    path: &str,
    counter_style: &str,
) -> Option<String> {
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
    let page_expr = format!("counter(page, {counter_style})");
    let pages_expr = format!("counter(pages, {counter_style})");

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
                        parts.push(page_expr.clone());
                    } else if word.eq_ignore_ascii_case("NUMPAGES")
                        || word.eq_ignore_ascii_case("SECTIONPAGES")
                    {
                        flush_lit(&mut literal, &mut parts);
                        parts.push(pages_expr.clone());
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
                        parts.push(page_expr.clone());
                    } else if word.eq_ignore_ascii_case("NUMPAGES")
                        || word.eq_ignore_ascii_case("SECTIONPAGES")
                    {
                        flush_lit(&mut literal, &mut parts);
                        parts.push(pages_expr.clone());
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
                let inside_simple_page = std::iter::successors(Some(node), |n| n.parent())
                    .find(|a| a.matches("fldSimple"))
                    .and_then(|f| attr_local(f, "instr"))
                    .and_then(|fi| fi.split_whitespace().next())
                    .is_some_and(|w| {
                        w.eq_ignore_ascii_case("PAGE")
                            || w.eq_ignore_ascii_case("NUMPAGES")
                            || w.eq_ignore_ascii_case("SECTIONPAGES")
                    });
                let suppress = inside_simple_page
                    || (in_field
                        && in_result
                        && instr.split_whitespace().next().is_some_and(|w| {
                            w.eq_ignore_ascii_case("PAGE")
                                || w.eq_ignore_ascii_case("NUMPAGES")
                                || w.eq_ignore_ascii_case("SECTIONPAGES")
                        }));
                if !suppress && (!in_field || in_result) {
                    literal.push_str(&node.text());
                }
            }
            "tab" | "ptab" => literal.push(' '),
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
    let doc = package.xml(path);
    let rels = if doc.is_some() {
        package.relationships(path)
    } else {
        HashMap::new()
    };
    NoteStore {
        doc,
        rels,
        tag_name,
    }
}

fn render_section_footnotes(
    ctx: &mut RenderCtx<'_>,
    store: &NoteStore,
    entries: &[(String, usize)],
    path: &str,
    out: &mut String,
) {
    let Some(doc) = &store.doc else {
        return;
    };
    let Some(root) = doc.root() else {
        return;
    };
    let mut note_ctx = ctx.with_rels(&store.rels);
    let mut section_html = String::new();
    for (id, label) in entries {
        let Some(note) = root
            .elements()
            .find(|n| n.matches(store.tag_name) && attr_local(*n, "id") == Some(id.as_str()))
        else {
            continue;
        };
        if matches!(
            attr_local(note, "type"),
            Some("separator" | "continuationSeparator" | "continuationNotice")
        ) {
            continue;
        }
        let note_id = identifier("fn-", id);
        let mut inner = String::new();
        for child in note.elements() {
            note_ctx.render_block(child, path, &mut inner, 0);
        }
        let _ = write!(
            section_html,
            "<div id=\"{}\" class=\"rupdf-footnote-body\" role=\"doc-footnote\">",
            escape_attribute(&note_id)
        );
        if (inner.starts_with("<p>") || inner.starts_with("<p "))
            && let Some(close) = inner.find('>')
        {
            section_html.push_str(&inner[..=close]);
            let _ = write!(section_html, "<strong>[{label}]</strong> ");
            section_html.push_str(&inner[close + 1..]);
        } else {
            let _ = write!(section_html, "<strong>[{label}]</strong> {inner}");
        }
        section_html.push_str("</div>");
    }
    let remaining = note_ctx.blocks_left;
    ctx.blocks_left = remaining;
    if !section_html.is_empty() {
        out.push_str("<aside class=\"rupdf-footnote-container\">");
        out.push_str(&section_html);
        out.push_str("</aside>");
    }
}

fn build_notes_chapter(
    ctx: &mut RenderCtx<'_>,
    endnotes: &NoteStore,
    comments: &NoteStore,
    title: &str,
    language: Option<&str>,
) -> Option<Chapter> {
    let show_comments = ctx.include_comments && !ctx.used_comments.is_empty();
    if ctx.used_endnotes.is_empty() && !show_comments {
        return None;
    }
    let mut out = String::new();
    let en_ids = ctx.used_endnotes.clone();
    let cm_ids = if show_comments {
        ctx.used_comments.clone()
    } else {
        Vec::new()
    };
    let notes_path = "text/notes.xhtml";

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
// Body, Paragraph, Run, Field, Symbol, Ruby, Image, and Table Rendering
// ---------------------------------------------------------------------------

fn is_skipped_meta_tag(name: &str) -> bool {
    matches!(
        name,
        "pPr"
            | "rPr"
            | "tblPr"
            | "tblGrid"
            | "trPr"
            | "tcPr"
            | "sectPr"
            | "sdtPr"
            | "sdtEndPr"
            | "customXmlPr"
            | "smartTagPr"
            | "rubyPr"
            | "proofErr"
            | "permStart"
            | "permEnd"
            | "bookmarkEnd"
            | "commentRangeStart"
            | "commentRangeEnd"
            | "moveFromRangeStart"
            | "moveFromRangeEnd"
            | "moveToRangeStart"
            | "moveToRangeEnd"
            | "lastRenderedPageBreak"
            | "annotationRef"
    )
}

struct RenderCtx<'a> {
    package: &'a Package,
    rels: &'a Relationships,
    theme: &'a Theme,
    styles: &'a Styles,
    numbering: &'a Numbering,
    bookmarks: &'a HashMap<String, String>,
    tracked: TrackedChanges,
    include_comments: bool,
    in_deleted_block: bool,
    cell_override: Option<(ParaStyle, RunStyle)>,
    page_fields: Option<PageFieldInfo>,
    counters: &'a mut ListCounters,
    used_footnotes: &'a mut Vec<String>,
    section_footnotes: &'a mut Vec<(String, usize)>,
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
            include_comments: self.include_comments,
            in_deleted_block: self.in_deleted_block,
            cell_override: None,
            page_fields: self.page_fields.clone(),
            counters: self.counters,
            used_footnotes: self.used_footnotes,
            section_footnotes: self.section_footnotes,
            used_endnotes: self.used_endnotes,
            used_comments: self.used_comments,
            toc: self.toc,
            heading_id: self.heading_id,
            blocks_left: self.blocks_left,
        }
    }

    fn eval_page_field(&self, instr: &str) -> Option<String> {
        let word = instr.split_whitespace().next()?;
        let info = self.page_fields.as_ref();
        if word.eq_ignore_ascii_case("PAGE") {
            let n = info.map_or(1, |i| i.page_num);
            let fmt = info.map_or("decimal", |i| i.num_fmt.as_str());
            return Some(format_number(n, fmt));
        }
        if word.eq_ignore_ascii_case("NUMPAGES") || word.eq_ignore_ascii_case("SECTIONPAGES") {
            let n = info.map_or(1, |i| i.total_pages);
            let fmt = info.map_or("decimal", |i| i.num_fmt.as_str());
            return Some(format_number(n, fmt));
        }
        None
    }

    fn render_block(&mut self, node: Node<'_>, path: &str, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH || self.blocks_left == 0 {
            return;
        }
        let local = node.local_name();
        if is_skipped_meta_tag(local) {
            return;
        }
        self.blocks_left -= 1;
        match local {
            "p" => self.render_paragraph(node, path, out, depth),
            "tbl" => self.render_table(node, path, out, depth),
            "sdt" => {
                if let Some(content) = node.child("sdtContent") {
                    for child in content.elements() {
                        self.render_block(child, path, out, depth + 1);
                    }
                }
            }
            "customXml" | "smartTag" => {
                for child in node.elements() {
                    self.render_block(child, path, out, depth + 1);
                }
            }
            "dir" | "bdo" => {
                let dir = attr_local(node, "val").filter(|&v| v == "rtl" || v == "ltr");
                if let Some(d) = dir {
                    let _ = write!(out, "<div dir=\"{d}\">");
                }
                for child in node.elements() {
                    self.render_block(child, path, out, depth + 1);
                }
                if dir.is_some() {
                    out.push_str("</div>");
                }
            }
            "AlternateContent" => {
                if let Some(branch) = choose_docx_mc_branch(node) {
                    for child in branch.elements() {
                        self.render_block(child, path, out, depth + 1);
                    }
                }
            }
            "oMathPara" | "oMath" => {
                out.push_str(&omml_to_mathml(node, true));
            }
            "ins" | "moveTo" => match self.tracked {
                TrackedChanges::Accept => {
                    for child in node.elements() {
                        self.render_block(child, path, out, depth + 1);
                    }
                }
                TrackedChanges::Reject => {}
                TrackedChanges::Show => {
                    out.push_str("<ins class=\"tracked\">");
                    for child in node.elements() {
                        self.render_block(child, path, out, depth + 1);
                    }
                    out.push_str("</ins>");
                }
            },
            "del" | "moveFrom" => match self.tracked {
                TrackedChanges::Accept => {}
                TrackedChanges::Reject => {
                    let prev = self.in_deleted_block;
                    self.in_deleted_block = true;
                    for child in node.elements() {
                        self.render_block(child, path, out, depth + 1);
                    }
                    self.in_deleted_block = prev;
                }
                TrackedChanges::Show => {
                    out.push_str("<del class=\"tracked\">");
                    let prev = self.in_deleted_block;
                    self.in_deleted_block = true;
                    for child in node.elements() {
                        self.render_block(child, path, out, depth + 1);
                    }
                    self.in_deleted_block = prev;
                    out.push_str("</del>");
                }
            },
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
            "control" => {
                self.package
                    .diagnostics
                    .warn("skipped ActiveX control in Word document");
            }
            _ => {
                // Never silently drop unrecognized wrapper containers in block position.
                for child in node.elements() {
                    self.render_block(child, path, out, depth + 1);
                }
            }
        }
    }

    fn render_paragraph(&mut self, para: Node<'_>, path: &str, out: &mut String, depth: usize) {
        let ppr = para.child("pPr");
        let style_id = ppr
            .and_then(|p| p.child("pStyle"))
            .and_then(|s| attr_local(s, "val"));
        let (mut pstyle, mut rstyle) = self.styles.resolve_para(style_id);
        if let Some((cell_p, cell_r)) = &self.cell_override {
            pstyle.merge_from(cell_p);
            rstyle.merge_from(cell_r);
        }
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

        let mut field = FieldState {
            in_deleted: self.in_deleted_block,
            tabs: pstyle.tabs,
            ..FieldState::default()
        };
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
            let local = child.local_name();
            if is_skipped_meta_tag(local) {
                continue;
            }
            match local {
                "r" => self.render_run(child, path, para_run, field, out, depth + 1),
                "hyperlink" => self.render_hyperlink(child, path, para_run, field, out, depth + 1),
                "fldSimple" => {
                    let instr = attr_local(child, "instr").unwrap_or_default();
                    if let Some(page_str) = self.eval_page_field(instr) {
                        let mut css = Css::default();
                        para_run.apply_css(&mut css);
                        if css.is_empty() {
                            push_text(out, &page_str);
                        } else {
                            let _ = write!(out, "<span{}>", css.attribute());
                            push_text(out, &page_str);
                            out.push_str("</span>");
                        }
                    } else {
                        let link = parse_field_hyperlink(instr, self.bookmarks);
                        if let Some(href) = &link {
                            let _ = write!(out, "<a href=\"{}\">", escape_attribute(href));
                        }
                        self.render_para_children(child, path, para_run, field, out, depth + 1);
                        if link.is_some() {
                            out.push_str("</a>");
                        }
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
                "ruby" => {
                    self.render_ruby(child, path, para_run, field, out, depth + 1);
                }
                "dir" => {
                    let dir = attr_local(child, "val").filter(|&v| v == "rtl" || v == "ltr");
                    if let Some(d) = dir {
                        let _ = write!(out, "<bdi dir=\"{d}\">");
                    } else {
                        out.push_str("<bdi>");
                    }
                    self.render_para_children(child, path, para_run, field, out, depth + 1);
                    out.push_str("</bdi>");
                }
                "bdo" => {
                    let dir = attr_local(child, "val")
                        .filter(|&v| v == "rtl" || v == "ltr")
                        .unwrap_or("ltr");
                    let _ = write!(out, "<bdo dir=\"{dir}\">");
                    self.render_para_children(child, path, para_run, field, out, depth + 1);
                    out.push_str("</bdo>");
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
                "customXml" | "smartTag" => {
                    self.render_para_children(child, path, para_run, field, out, depth + 1);
                }
                "AlternateContent" => {
                    if let Some(branch) = choose_docx_mc_branch(child) {
                        self.render_para_children(branch, path, para_run, field, out, depth + 1);
                    }
                }
                "drawing" => {
                    self.render_drawing(child, path, out, depth + 1);
                }
                "pict" => {
                    self.render_vml_pict(child, path, out, depth + 1);
                }
                "object" => {
                    self.render_ole_object(child, path, out, depth + 1);
                }
                "control" => {
                    self.package
                        .diagnostics
                        .warn("skipped ActiveX control in Word document");
                }
                "commentReference" => {
                    if self.include_comments
                        && let Some(id) = attr_local(child, "id")
                    {
                        let num = record_note_ref(self.used_comments, id);
                        let _ = write!(
                            out,
                            "<span class=\"comment-ref\"><a href=\"/text/notes.xhtml#{}\">[c{num}]</a></span>",
                            escape_attribute(&identifier("cm-", id))
                        );
                    }
                }
                _ => {
                    // Never silently drop unrecognized inline wrapper containers.
                    self.render_para_children(child, path, para_run, field, out, depth + 1);
                }
            }
        }
    }

    fn render_ruby(
        &mut self,
        ruby: Node<'_>,
        path: &str,
        para_run: &RunStyle,
        field: &mut FieldState,
        out: &mut String,
        depth: usize,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        out.push_str("<ruby><rb>");
        if let Some(base) = ruby.child("rubyBase") {
            self.render_para_children(base, path, para_run, field, out, depth + 1);
        }
        out.push_str("</rb><rt>");
        if let Some(rt) = ruby.child("rt") {
            self.render_para_children(rt, path, para_run, field, out, depth + 1);
        }
        out.push_str("</rt></ruby>");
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
        self.render_para_children(parent, path, para_run, field, out, depth + 1);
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
        let href = attr_rel_id(node)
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
                            field.suppress_result = false;
                            field.instr.clear();
                        }
                    }
                    Some("separate") if field.depth == 1 => {
                        field.in_result = true;
                        if let Some(page_str) = self.eval_page_field(&field.instr) {
                            push_text(&mut inner, &page_str);
                            field.suppress_result = true;
                        } else if let Some(href) =
                            parse_field_hyperlink(&field.instr, self.bookmarks)
                        {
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
                            field.suppress_result = false;
                            field.instr.clear();
                        }
                        field.depth = field.depth.saturating_sub(1);
                    }
                    _ => {}
                },
                "instrText" | "delInstrText" => {
                    if field.depth > 0 && !field.in_result {
                        field.instr.push_str(&child.text());
                    }
                }
                "t" => {
                    if !field.suppress_result && (field.depth == 0 || field.in_result) {
                        push_text(&mut inner, &child.text());
                    }
                }
                "delText" if is_deleted => {
                    if !field.suppress_result && (field.depth == 0 || field.in_result) {
                        push_text(&mut inner, &child.text());
                    }
                }
                "sym" => {
                    let sym_font = attr_local(child, "font").unwrap_or_default();
                    let sym_char = attr_local(child, "char").unwrap_or_default();
                    if let Some(ch) = decode_w_sym(sym_font, sym_char) {
                        let mut buf = [0_u8; 4];
                        push_text(&mut inner, ch.encode_utf8(&mut buf));
                    }
                }
                "tab" => {
                    let stop = field.tabs.get(field.tab_index).copied();
                    field.tab_index = field.tab_index.saturating_add(1);
                    emit_tab_span(
                        stop.map_or(TabLeader::None, |s| s.leader),
                        stop.map(|s| s.align),
                        stop.map(|s| s.pos_pt),
                        &mut inner,
                    );
                }
                "ptab" => {
                    let leader = parse_tab_leader(attr_local(child, "leader"));
                    let align = attr_local(child, "alignment");
                    emit_tab_span(leader, align, None, &mut inner);
                }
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
                        if !self
                            .section_footnotes
                            .iter()
                            .any(|(existing, _)| existing == id)
                        {
                            self.section_footnotes.push((id.to_owned(), num));
                        }
                        let _ = write!(
                            inner,
                            "<sup><a class=\"note-ref\" role=\"doc-noteref\" href=\"#{}\">{num}</a></sup>",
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
                    if self.include_comments
                        && let Some(id) = attr_local(child, "id")
                    {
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
                "object" => {
                    self.render_ole_object(child, path, &mut inner, depth + 1);
                }
                "control" => {
                    self.package
                        .diagnostics
                        .warn("skipped ActiveX control in Word document");
                }
                "AlternateContent" => {
                    if let Some(branch) = choose_docx_mc_branch(child) {
                        for sub in branch.elements() {
                            match sub.local_name() {
                                "drawing" => self.render_drawing(sub, path, &mut inner, depth + 1),
                                "pict" => self.render_vml_pict(sub, path, &mut inner, depth + 1),
                                "object" => {
                                    self.render_ole_object(sub, path, &mut inner, depth + 1);
                                }
                                "r" => {
                                    self.render_run(
                                        sub,
                                        path,
                                        para_run,
                                        field,
                                        &mut inner,
                                        depth + 1,
                                    );
                                }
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

    // -----------------------------------------------------------------------
    // DrawingML, Wordprocessing Shapes (`wps:wsp`), Groups (`wpg:wgp`) & VML
    // -----------------------------------------------------------------------

    fn render_drawing(&mut self, drawing: Node<'_>, path: &str, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let anchor = drawing.child("anchor");
        let container = drawing.child("inline").or(anchor).unwrap_or(drawing);

        let top_extent = container.child("extent").and_then(|e| {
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

        let top_alt = container
            .child("docPr")
            .and_then(|d| attr_local(d, "descr").or_else(|| attr_local(d, "name")))
            .unwrap_or("");

        if let Some(gd) = container
            .child("graphic")
            .and_then(|g| g.child("graphicData"))
        {
            self.render_graphic_data(gd, top_extent, float_side, top_alt, path, out, depth + 1);
        } else {
            self.render_drawing_subtree(
                container,
                top_extent,
                float_side,
                top_alt,
                path,
                out,
                depth + 1,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_graphic_data(
        &mut self,
        gd: Node<'_>,
        top_extent: Option<(f32, f32)>,
        float_side: Option<&'static str>,
        top_alt: &str,
        path: &str,
        out: &mut String,
        depth: usize,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        let uri = attr_local(gd, "uri").unwrap_or_default();
        if uri.contains("/diagram") {
            self.package
                .diagnostics
                .warn("approximated or skipped SmartArt diagram in Word document");
            return;
        }
        if uri.contains("/model3d") {
            self.package
                .diagnostics
                .warn("skipped 3D model in Word document");
            return;
        }
        if uri.contains("/chart")
            && let Some(chart_ref) = gd.find("chart")
            && let Some(rid) = attr_rel_id(chart_ref)
            && let Some(rel) = self.rels.get(rid)
            && !rel.is_external
        {
            self.package.diagnostics.warn(format!(
                "approximated Word chart ({}) from cached text",
                rel.target
            ));
            if let Some(cdoc) = self.package.xml(&rel.target)
                && let Some(croot) = cdoc.root()
            {
                let title = croot
                    .find("title")
                    .map(|t| squeeze(&t.text()))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "Chart".to_owned());
                out.push_str("<div class=\"textbox\"><strong>");
                push_text(out, &title);
                out.push_str("</strong></div>");
            }
            return;
        }

        self.render_drawing_subtree(gd, top_extent, float_side, top_alt, path, out, depth + 1);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_drawing_subtree(
        &mut self,
        node: Node<'_>,
        inherited_extent: Option<(f32, f32)>,
        float_side: Option<&'static str>,
        alt_fallback: &str,
        path: &str,
        out: &mut String,
        depth: usize,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        for child in node.elements() {
            match child.local_name() {
                "AlternateContent" => {
                    if let Some(branch) = choose_docx_mc_branch(child) {
                        self.render_drawing_subtree(
                            branch,
                            inherited_extent,
                            float_side,
                            alt_fallback,
                            path,
                            out,
                            depth + 1,
                        );
                    }
                }
                "wgp" | "grpSp" => {
                    // Render ALL children inside `<wpg:wgp>` drawing groups!
                    self.render_drawing_subtree(
                        child,
                        None,
                        None,
                        alt_fallback,
                        path,
                        out,
                        depth + 1,
                    );
                }
                "wsp" | "sp" => {
                    let own_ext = shape_xfrm_extent(child).or(inherited_extent);
                    if let Some(txbx) = child
                        .child("txbx")
                        .and_then(|t| t.child("txbxContent"))
                        .or_else(|| child.find("txbxContent"))
                    {
                        let mut css = Css::default();
                        if let Some((w, _)) = own_ext
                            && w > 10.0
                        {
                            css.set("width", Pt(w));
                        }
                        if let Some(side) = float_side {
                            css.set("float", side);
                            css.set("margin", "4pt 8pt");
                        }
                        let _ = write!(out, "<div class=\"textbox\"{}>", css.attribute());
                        for block in txbx.elements() {
                            self.render_block(block, path, out, depth + 1);
                        }
                        out.push_str("</div>");
                    }
                    if let Some(blip) = child
                        .child("spPr")
                        .and_then(|s| s.child("blipFill"))
                        .and_then(|b| b.child("blip"))
                    {
                        self.emit_blip_img(blip, own_ext, float_side, alt_fallback, out);
                    }
                }
                "pic" => {
                    let own_ext = shape_xfrm_extent(child).or(inherited_extent);
                    let alt = child
                        .child("nvPicPr")
                        .and_then(|n| n.child("cNvPr"))
                        .and_then(|c| attr_local(c, "descr").or_else(|| attr_local(c, "name")))
                        .unwrap_or(alt_fallback);
                    if let Some(blip) = child
                        .child("blipFill")
                        .and_then(|b| b.child("blip"))
                        .or_else(|| child.find("blip"))
                    {
                        self.emit_blip_img(blip, own_ext, float_side, alt, out);
                    }
                }
                "blip" => {
                    self.emit_blip_img(child, inherited_extent, float_side, alt_fallback, out);
                }
                "txbxContent" => {
                    out.push_str("<div class=\"textbox\">");
                    for block in child.elements() {
                        self.render_block(block, path, out, depth + 1);
                    }
                    out.push_str("</div>");
                }
                _ => {
                    self.render_drawing_subtree(
                        child,
                        inherited_extent,
                        float_side,
                        alt_fallback,
                        path,
                        out,
                        depth + 1,
                    );
                }
            }
        }
    }

    fn emit_blip_img(
        &self,
        blip: Node<'_>,
        extent: Option<(f32, f32)>,
        float_side: Option<&'static str>,
        alt: &str,
        out: &mut String,
    ) {
        let Some(rid) = attr_local(blip, "embed") else {
            return;
        };
        let Some(rel) = self.rels.get(rid) else {
            return;
        };
        if rel.is_external || !self.package.archive.contains(&rel.target) {
            return;
        }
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
        let _ = write!(
            out,
            "<img src=\"{}\" alt=\"{}\"{}/>",
            escape_attribute(&address(&rel.target)),
            escape_attribute(alt),
            css.attribute()
        );
    }

    fn render_vml_pict(&mut self, pict: Node<'_>, path: &str, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let shape_dims = parse_vml_style_dims(attr_local(pict, "style"));
        for child in pict.elements() {
            match child.local_name() {
                "txbxContent" => {
                    out.push_str("<div class=\"textbox\">");
                    for block in child.elements() {
                        self.render_block(block, path, out, depth + 1);
                    }
                    out.push_str("</div>");
                }
                "imagedata" => {
                    if let Some(rid) = attr_rel_id(child)
                        && let Some(rel) = self.rels.get(rid)
                        && !rel.is_external
                        && self.package.archive.contains(&rel.target)
                    {
                        let mut css = Css::default();
                        if let Some((w, h)) = shape_dims {
                            if w > 0.0 {
                                css.set("width", Pt(w));
                            }
                            if h > 0.0 {
                                css.set("height", Pt(h));
                            }
                        }
                        let alt = attr_local(child, "title").unwrap_or("");
                        let _ = write!(
                            out,
                            "<img src=\"{}\" alt=\"{}\"{}/>",
                            escape_attribute(&address(&rel.target)),
                            escape_attribute(alt),
                            css.attribute()
                        );
                    }
                }
                // Recurse into `<v:group>`, `<v:shape>`, `<v:rect>`, `<v:textbox>`, etc. so ALL
                // children in a VML group are rendered!
                _ => self.render_vml_pict(child, path, out, depth + 1),
            }
        }
    }

    fn render_ole_object(&mut self, obj: Node<'_>, path: &str, out: &mut String, depth: usize) {
        let before = out.len();
        self.render_vml_pict(obj, path, out, depth + 1);
        if out.len() == before {
            if obj.child("control").is_some() {
                self.package
                    .diagnostics
                    .warn("skipped ActiveX control inside w:object");
            } else {
                self.package
                    .diagnostics
                    .warn("skipped embedded OLE object without preview image");
            }
        }
    }

    // -----------------------------------------------------------------------
    // Tables with Wrapper Descent & Conditional `tblStylePr` (`REF-06`, `REF-17`)
    // -----------------------------------------------------------------------

    fn render_table(&mut self, tbl: Node<'_>, path: &str, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let tbl_pr = tbl.child("tblPr");
        let tbl_style_id = tbl_pr
            .and_then(|p| p.child("tblStyle"))
            .and_then(|s| attr_local(s, "val"));
        let resolved_tbl = self.styles.resolve_table(tbl_style_id);
        let look = TableLook::from_tbl_pr(tbl_pr);
        let mut borders = resolved_tbl.borders.clone();
        let mut default_shd = resolved_tbl.shading.clone();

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

        // Collect `<w:tr>` rows descending through wrappers (`w:sdt`, `w:customXml`, tracked).
        let mut rows: Vec<Node<'_>> = Vec::new();
        collect_table_rows(tbl, self.tracked, &mut rows, 0);
        if rows.len() > super::MAX_ROWS {
            rows.truncate(super::MAX_ROWS);
        }

        // Two-pass vertical merge resolution (`w:vMerge`).
        let mut cell_matrix: Vec<Vec<TableCellPlan<'_>>> = Vec::with_capacity(rows.len());
        let mut active_vmerge: HashMap<usize, (usize, usize)> = HashMap::new();
        let mut total_cols = grid_cols.len();

        for (r_idx, &row) in rows.iter().enumerate() {
            let mut raw_tcs: Vec<Node<'_>> = Vec::new();
            collect_row_cells(row, self.tracked, &mut raw_tcs, 0);
            let mut row_cells = Vec::new();
            let mut col = 0_usize;
            for tc in raw_tcs {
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
                            col_idx: col,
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
                            col_idx: col,
                            colspan,
                            rowspan: 1,
                        });
                    }
                }
                col += colspan;
            }
            total_cols = total_cols.max(col);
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
        let num_rows = rows.len();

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
            let is_first_row = look.first_row && (r_idx == 0 || r_idx < header_count);
            let is_last_row =
                look.last_row && num_rows > 1 && r_idx + 1 == num_rows && !is_first_row;
            let cell_tag = if r_idx < header_count || (is_first_row && r_idx == 0) {
                "th"
            } else {
                "td"
            };

            for cell in cells {
                let is_first_col = look.first_col && cell.col_idx == 0;
                let is_last_col = look.last_col
                    && total_cols > 1
                    && cell.col_idx + cell.colspan >= total_cols
                    && !is_first_col;

                // Evaluate conditional table formatting (`w:tblStylePr`) in priority order.
                let mut eff_cond = TableCondStyle {
                    para: resolved_tbl.base_para.clone(),
                    run: resolved_tbl.base_run.clone(),
                    shading: default_shd.clone(),
                    borders: TableBorders {
                        top: borders.inside_h.clone(),
                        bottom: borders.inside_h.clone(),
                        left: borders.inside_v.clone(),
                        right: borders.inside_v.clone(),
                        ..TableBorders::default()
                    },
                    valign: None,
                };

                if look.v_band && !is_first_col && !is_last_col {
                    let band_col = cell.col_idx.saturating_sub(usize::from(look.first_col));
                    let band_idx = (band_col / resolved_tbl.col_band_size.max(1)) % 2;
                    let key = if band_idx == 0 {
                        "band1Vert"
                    } else {
                        "band2Vert"
                    };
                    if let Some(c) = resolved_tbl.conds.get(key) {
                        eff_cond.merge_from(c);
                    }
                }
                if look.h_band && !is_first_row && !is_last_row {
                    let header_skip = if look.first_row {
                        header_count.max(1)
                    } else {
                        0
                    };
                    let band_row = r_idx.saturating_sub(header_skip);
                    let band_idx = (band_row / resolved_tbl.row_band_size.max(1)) % 2;
                    let key = if band_idx == 0 {
                        "band1Horz"
                    } else {
                        "band2Horz"
                    };
                    if let Some(c) = resolved_tbl.conds.get(key) {
                        eff_cond.merge_from(c);
                    }
                }
                if is_first_col && let Some(c) = resolved_tbl.conds.get("firstCol") {
                    eff_cond.merge_from(c);
                }
                if is_last_col && let Some(c) = resolved_tbl.conds.get("lastCol") {
                    eff_cond.merge_from(c);
                }
                if is_first_row && let Some(c) = resolved_tbl.conds.get("firstRow") {
                    eff_cond.merge_from(c);
                }
                if is_last_row && let Some(c) = resolved_tbl.conds.get("lastRow") {
                    eff_cond.merge_from(c);
                }
                let corner = match (is_first_row, is_last_row, is_first_col, is_last_col) {
                    (true, _, true, _) => Some("nwCell"),
                    (true, _, _, true) => Some("neCell"),
                    (_, true, true, _) => Some("swCell"),
                    (_, true, _, true) => Some("seCell"),
                    _ => None,
                };
                if let Some(ck) = corner
                    && let Some(c) = resolved_tbl.conds.get(ck)
                {
                    eff_cond.merge_from(c);
                }

                let mut td_css = Css::default();
                if cell_tag == "th" && eff_cond.para.align.is_none() {
                    // Override browser `th { text-align: center }` default unless style specifies it.
                    td_css.set("text-align", "left");
                }
                if cell_tag == "th" && eff_cond.run.bold != Some(true) {
                    td_css.set("font-weight", "normal");
                }
                if let Some(b) = &eff_cond.borders.top {
                    td_css.set("border-top", b);
                }
                if let Some(b) = &eff_cond.borders.bottom {
                    td_css.set("border-bottom", b);
                }
                if let Some(b) = &eff_cond.borders.left {
                    td_css.set("border-left", b);
                }
                if let Some(b) = &eff_cond.borders.right {
                    td_css.set("border-right", b);
                }
                if let Some(bg) = &eff_cond.shading {
                    td_css.set("background-color", bg);
                }
                if let Some(va) = eff_cond.valign {
                    td_css.set("vertical-align", va);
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

                let prev_cell_override = self.cell_override.replace((eff_cond.para, eff_cond.run));
                for child in cell.node.elements() {
                    if !child.matches("tcPr") {
                        self.render_block(child, path, out, depth + 1);
                    }
                }
                self.cell_override = prev_cell_override;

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

fn collect_table_rows<'doc>(
    parent: Node<'doc>,
    tracked: TrackedChanges,
    out: &mut Vec<Node<'doc>>,
    depth: usize,
) {
    if depth > MAX_DEPTH {
        return;
    }
    for child in parent.elements() {
        match child.local_name() {
            "tr" => out.push(child),
            "sdt" => {
                if let Some(c) = child.child("sdtContent") {
                    collect_table_rows(c, tracked, out, depth + 1);
                }
            }
            "customXml" | "smartTag" => collect_table_rows(child, tracked, out, depth + 1),
            "ins" | "moveTo" if tracked != TrackedChanges::Reject => {
                collect_table_rows(child, tracked, out, depth + 1);
            }
            "del" | "moveFrom" if tracked != TrackedChanges::Accept => {
                collect_table_rows(child, tracked, out, depth + 1);
            }
            "AlternateContent" => {
                if let Some(b) = choose_docx_mc_branch(child) {
                    collect_table_rows(b, tracked, out, depth + 1);
                }
            }
            _ => {}
        }
    }
}

fn collect_row_cells<'doc>(
    parent: Node<'doc>,
    tracked: TrackedChanges,
    out: &mut Vec<Node<'doc>>,
    depth: usize,
) {
    if depth > MAX_DEPTH {
        return;
    }
    for child in parent.elements() {
        match child.local_name() {
            "tc" => out.push(child),
            "sdt" => {
                if let Some(c) = child.child("sdtContent") {
                    collect_row_cells(c, tracked, out, depth + 1);
                }
            }
            "customXml" | "smartTag" => collect_row_cells(child, tracked, out, depth + 1),
            "ins" | "moveTo" if tracked != TrackedChanges::Reject => {
                collect_row_cells(child, tracked, out, depth + 1);
            }
            "del" | "moveFrom" if tracked != TrackedChanges::Accept => {
                collect_row_cells(child, tracked, out, depth + 1);
            }
            "AlternateContent" => {
                if let Some(b) = choose_docx_mc_branch(child) {
                    collect_row_cells(b, tracked, out, depth + 1);
                }
            }
            _ => {}
        }
    }
}

fn shape_xfrm_extent(shape: Node<'_>) -> Option<(f32, f32)> {
    let ext = shape
        .child("spPr")
        .and_then(|s| s.child("xfrm"))
        .and_then(|x| x.child("ext"))?;
    let cx = attr_local(ext, "cx")?.parse::<f32>().ok()?;
    let cy = attr_local(ext, "cy")?.parse::<f32>().ok()?;
    Some((emu_to_pt(cx), emu_to_pt(cy)))
}

fn parse_vml_style_dims(style_str: Option<&str>) -> Option<(f32, f32)> {
    let s = style_str?;
    let mut w = 0.0_f32;
    let mut h = 0.0_f32;
    for part in s.split(';') {
        let Some((k, v)) = part.split_once(':') else {
            continue;
        };
        match k.trim().to_ascii_lowercase().as_str() {
            "width" => w = length(v.trim()).unwrap_or(0.0),
            "height" => h = length(v.trim()).unwrap_or(0.0),
            _ => {}
        }
    }
    (w > 0.0 || h > 0.0).then_some((w, h))
}

fn emit_tab_span(leader: TabLeader, align: Option<&str>, pos_pt: Option<f32>, out: &mut String) {
    let border_style = match leader {
        TabLeader::Dot => Some("dotted"),
        TabLeader::Hyphen => Some("dashed"),
        TabLeader::Underscore => Some("solid"),
        TabLeader::None => None,
    };
    if border_style.is_none() && !matches!(align, Some("right" | "center")) {
        out.push_str("&#160;&#160;&#160;&#160;");
        return;
    }
    let width = pos_pt.map_or(36.0, |p| (p * 0.2).clamp(24.0, 140.0));
    let mut css = Css::default();
    css.set("display", "inline-block");
    css.set("min-width", Pt(width));
    if let Some(bs) = border_style {
        css.set("border-bottom", format!("0.75pt {bs} currentColor"));
    }
    let _ = write!(
        out,
        "<span class=\"tab-leader\"{}>&#160;</span>",
        css.attribute()
    );
}

/// Maps `<w:sym w:font="..." w:char="F0xx"/>` (Symbol, Wingdings, Webdings PUA, or Unicode hex)
/// to a standard Unicode character.
fn decode_w_sym(font: &str, hex_code: &str) -> Option<char> {
    let raw = u32::from_str_radix(hex_code.trim().trim_start_matches("0x"), 16).ok()?;
    let font_lc = font.trim().to_ascii_lowercase();
    let is_pua = (0xF020..=0xF0FF).contains(&raw);
    let low = if is_pua {
        (raw - 0xF000) as u8
    } else if raw <= 0xFF {
        raw as u8
    } else {
        0
    };

    if font_lc == "symbol" && (is_pua || (0x20..=0xFF).contains(&raw)) {
        return Some(decode_symbol_byte(low));
    }
    if (font_lc.starts_with("wingdings") || font_lc == "webdings")
        && (is_pua || (0x20..=0xFF).contains(&raw))
        && let Some(mapped) = decode_dingbat_byte(&font_lc, low)
    {
        return Some(mapped);
    }
    if !is_pua && !(0xE000..=0xF8FF).contains(&raw) {
        return char::from_u32(raw);
    }
    // Fallback for PUA characters when font name was omitted or custom.
    if is_pua {
        if let Some(mapped) = decode_dingbat_byte("wingdings", low) {
            return Some(mapped);
        }
        if (0x20..=0x7E).contains(&low) {
            return Some(low as char);
        }
        return Some('•');
    }
    None
}

fn decode_symbol_byte(b: u8) -> char {
    match b {
        0x22 => '∀',
        0x24 => '∃',
        0x27 => '∋',
        0x2A => '∗',
        0x2D => '−',
        0x40 => '≅',
        0x41 => 'Α',
        0x42 => 'Β',
        0x43 => 'Χ',
        0x44 => 'Δ',
        0x45 => 'Ε',
        0x46 => 'Φ',
        0x47 => 'Γ',
        0x48 => 'Η',
        0x49 => 'Ι',
        0x4A => 'ϑ',
        0x4B => 'Κ',
        0x4C => 'Λ',
        0x4D => 'Μ',
        0x4E => 'Ν',
        0x4F => 'Ο',
        0x50 => 'Π',
        0x51 => 'Θ',
        0x52 => 'Ρ',
        0x53 => 'Σ',
        0x54 => 'Τ',
        0x55 => 'Υ',
        0x56 => 'ς',
        0x57 => 'Ω',
        0x58 => 'Ξ',
        0x59 => 'Ψ',
        0x5A => 'Ζ',
        0x5C => '∴',
        0x5E => '⊥',
        0x61 => 'α',
        0x62 => 'β',
        0x63 => 'χ',
        0x64 => 'δ',
        0x65 => 'ε',
        0x66 => 'φ',
        0x67 => 'γ',
        0x68 => 'η',
        0x69 => 'ι',
        0x6A => 'ϕ',
        0x6B => 'κ',
        0x6C => 'λ',
        0x6D => 'μ',
        0x6E => 'ν',
        0x6F => 'ο',
        0x70 => 'π',
        0x71 => 'θ',
        0x72 => 'ρ',
        0x73 => 'σ',
        0x74 => 'τ',
        0x75 => 'υ',
        0x76 => 'ϖ',
        0x77 => 'ω',
        0x78 => 'ξ',
        0x79 => 'ψ',
        0x7A => 'ζ',
        0x7E => '∼',
        0xA0 => '€',
        0xA2 => '′',
        0xA3 => '≤',
        0xA4 => '⁄',
        0xA5 => '∞',
        0xA6 => 'ƒ',
        0xA7 => '♣',
        0xA8 => '♦',
        0xA9 => '♥',
        0xAA => '♠',
        0xAB => '↔',
        0xAC => '←',
        0xAD => '↑',
        0xAE => '→',
        0xAF => '↓',
        0xB0 => '°',
        0xB1 => '±',
        0xB2 => '″',
        0xB3 => '≥',
        0xB4 => '×',
        0xB5 => '∝',
        0xB6 => '∂',
        0xB7 => '•',
        0xB8 => '÷',
        0xB9 => '≠',
        0xBA => '≡',
        0xBB => '≈',
        0xBC => '…',
        0xC4 => '⊗',
        0xC5 => '⊕',
        0xC6 => '∅',
        0xC7 => '∩',
        0xC8 => '∪',
        0xC9 => '⊃',
        0xCA => '⊇',
        0xCB => '⊄',
        0xCC => '⊂',
        0xCD => '⊆',
        0xCE => '∈',
        0xCF => '∉',
        0xD0 => '∠',
        0xD1 => '∇',
        0xD2 | 0xE2 => '®',
        0xD3 | 0xE3 => '©',
        0xD4 | 0xE4 => '™',
        0xD5 => '∏',
        0xD6 => '√',
        0xD7 => '⋅',
        0xD8 => '¬',
        0xD9 => '∧',
        0xDA => '∨',
        0xDB => '⇔',
        0xDC => '⇐',
        0xDD => '⇑',
        0xDE => '⇒',
        0xDF => '⇓',
        0xE0 => '◊',
        0xE5 => '∑',
        0xF2 => '∫',
        0x20..=0x7D => b as char,
        _ => '•',
    }
}

fn decode_dingbat_byte(font_lc: &str, b: u8) -> Option<char> {
    if font_lc == "wingdings 2" {
        return Some(match b {
            0x50 => '✓',
            0x4F => '✗',
            0x52 => '☑',
            0xA3 => '☐',
            0x97 | 0x98 => '•',
            _ => return None,
        });
    }
    Some(match b {
        0x28 => '☎',
        0x2A => '✉',
        0x4A => '☺',
        0x4C => '☹',
        0x6C | 0x9F | 0xB7 => '•',
        0x6E | 0xA7 => '▪',
        0x6F | 0xA8 => '☐',
        0x75 | 0x77 => '◆',
        0x76 => '❖',
        0xAB => '★',
        0xD8 | 0xE8 => '➢',
        0xDF => '←',
        0xE0 => '→',
        0xE1 => '↑',
        0xE2 => '↓',
        0xFB | 0xFD => '✗',
        0xFC => '✓',
        0xFE => '☑',
        _ => return None,
    })
}

struct TableCellPlan<'doc> {
    node: Node<'doc>,
    col_idx: usize,
    colspan: usize,
    rowspan: usize,
}

#[derive(Default)]
struct FieldState {
    depth: usize,
    in_result: bool,
    suppress_result: bool,
    instr: String,
    link_open: bool,
    in_deleted: bool,
    tabs: Vec<TabStop>,
    tab_index: usize,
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
    use rupdf_core::CancelToken;
    use rupdf_display::{Event, PageOptions};
    use rupdf_font::FontLibrary;

    use super::super::super::package::testing::zip;
    use super::*;

    fn test_options() -> OpenOptions {
        OpenOptions {
            fonts: Arc::new(FontLibrary::bundled()),
            ..OpenOptions::default()
        }
    }

    fn collect_all_text(doc: &dyn PagedDocument) -> String {
        let pages = doc.page_count(&CancelToken::new()).expect("page count");
        let mut out = String::new();
        for p in 0..pages {
            let list = doc
                .display_list(p, &PageOptions::default())
                .expect("page renders");
            for event in list.events() {
                if let Event::FillText { text, .. } = event {
                    for span in &text.spans {
                        out.push_str(span.text());
                    }
                    out.push(' ');
                }
            }
            out.push('\n');
        }
        out
    }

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
        let accept_opts = test_options();
        let doc = open(Arc::clone(&data), &accept_opts).expect("opens DOCX");
        assert_eq!(doc.format(), DocumentFormat::Docx);
        assert_eq!(doc.metadata(MetadataKey::Title).as_deref(), Some("Report"));
        assert_eq!(doc.metadata(MetadataKey::Author).as_deref(), Some("Ada"));
        let outline = doc.outline();
        assert_eq!(outline.len(), 1);
        assert_eq!(outline[0].title, "Intro");
        let accepted_text = collect_all_text(doc.as_ref());
        assert!(accepted_text.contains("added"), "got: {accepted_text}");
        assert!(!accepted_text.contains("removed"), "got: {accepted_text}");

        let mut reject_opts = test_options();
        reject_opts.office.tracked_changes = crate::TrackedChanges::Reject;
        let rejected = open(Arc::clone(&data), &reject_opts).expect("opens rejected");
        let rejected_text = collect_all_text(rejected.as_ref());
        assert!(!rejected_text.contains("added"), "got: {rejected_text}");
        assert!(rejected_text.contains("removed"), "got: {rejected_text}");

        let mut markup_opts = test_options();
        markup_opts.office.tracked_changes = crate::TrackedChanges::ShowMarkup;
        let shown = open(data, &markup_opts).expect("opens with markup");
        let shown_text = collect_all_text(shown.as_ref());
        assert!(shown_text.contains("added"), "got: {shown_text}");
        assert!(shown_text.contains("removed"), "got: {shown_text}");
    }

    #[test]
    fn docx_wrappers_continuous_columns_inherited_headers_tblstylepr_and_comments() {
        let rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
        </Relationships>"#;
        let doc_rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rIdS" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
            <Relationship Id="rIdSet" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/settings" Target="settings.xml"/>
            <Relationship Id="rIdC" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/comments" Target="comments.xml"/>
            <Relationship Id="rIdHDef" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/header" Target="header1.xml"/>
            <Relationship Id="rIdImg1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/icon1.svg"/>
            <Relationship Id="rIdImg2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/icon2.svg"/>
        </Relationships>"#;
        let styles =
            br#"<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:style w:type="table" w:styleId="GridAccent">
              <w:name w:val="Grid Table Accent"/>
              <w:tblPr>
                <w:tblStyleRowBandSize w:val="1"/>
                <w:tblBorders>
                  <w:top w:val="single" w:sz="4" w:color="2F5597"/>
                  <w:bottom w:val="single" w:sz="4" w:color="2F5597"/>
                </w:tblBorders>
              </w:tblPr>
              <w:tblStylePr w:type="firstRow">
                <w:rPr><w:b/><w:color w:val="FFFFFF"/></w:rPr>
                <w:tcPr><w:shd w:val="clear" w:fill="2F5597"/></w:tcPr>
              </w:tblStylePr>
              <w:tblStylePr w:type="band1Horz">
                <w:tcPr><w:shd w:val="clear" w:fill="D9E2F3"/></w:tcPr>
              </w:tblStylePr>
            </w:style>
        </w:styles>"#;
        let settings =
            br#"<w:settings xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:evenAndOddHeaders/>
        </w:settings>"#;
        let header1 =
            br#"<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:tbl><w:tr>
              <w:tc><w:p><w:r><w:rPr><w:b/></w:rPr><w:t>RichCorp Header</w:t></w:r></w:p></w:tc>
              <w:tc><w:p><w:r><w:t>SecPage </w:t></w:r><w:fldSimple w:instr=" PAGE "/></w:p></w:tc>
            </w:tr></w:tbl>
        </w:hdr>"#;
        let comments = br#"<w:comments xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:comment w:id="7" w:author="Reviewer"><w:p><w:r><w:t>Verify figures.</w:t></w:r></w:p></w:comment>
        </w:comments>"#;
        let svg_img = br##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><rect width="20" height="20" fill="#2f5597"/></svg>"##;
        let document = br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
            xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:wpg="http://schemas.openxmlformats.org/office/word/2010/wordprocessingGroup"
            xmlns:wps="http://schemas.openxmlformats.org/office/word/2010/wordprocessingShape"
            xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"
            xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006">
            <w:body>
              <w:customXml w:element="banner">
                <w:p>
                  <w:pPr>
                    <w:tabs><w:tab w:val="right" w:leader="dot" w:pos="8640"/></w:tabs>
                    <w:sectPr>
                      <w:headerReference w:type="default" r:id="rIdHDef"/>
                      <w:pgSz w:w="12240" w:h="15840"/>
                      <w:cols w:num="1"/>
                    </w:sectPr>
                  </w:pPr>
                  <w:r><w:t>Executive Summary</w:t><w:tab/><w:sym w:font="Symbol" w:char="F061"/></w:r>
                </w:p>
              </w:customXml>
              <w:sdt>
                <w:sdtContent>
                  <w:p>
                    <w:smartTag w:element="person">
                      <w:r><w:t>Two-Column Body </w:t></w:r>
                    </w:smartTag>
                    <w:ruby>
                      <w:rt><w:r><w:t>kan</w:t></w:r></w:rt>
                      <w:rubyBase><w:r><w:t>BaseKanji</w:t></w:r></w:rubyBase>
                    </w:ruby>
                    <w:commentReference w:id="7"/>
                  </w:p>
                  <w:p>
                    <w:r>
                      <mc:AlternateContent>
                        <mc:Choice Requires="wpg">
                          <w:drawing><wp:inline><wp:extent cx="914400" cy="457200"/>
                            <a:graphic><a:graphicData uri="http://schemas.microsoft.com/office/word/2010/wordprocessingGroup">
                              <wpg:wgp>
                                <pic:pic><pic:blipFill><a:blip r:embed="rIdImg1"/></pic:blipFill></pic:pic>
                                <pic:pic><pic:blipFill><a:blip r:embed="rIdImg2"/></pic:blipFill></pic:pic>
                                <wps:wsp><wps:txbx><w:txbxContent><w:p><w:r><w:t>GroupBoxText</w:t></w:r></w:p></w:txbxContent></wps:txbx></wps:wsp>
                              </wpg:wgp>
                            </a:graphicData></a:graphic>
                          </wp:inline></w:drawing>
                        </mc:Choice>
                      </mc:AlternateContent>
                    </w:r>
                  </w:p>
                  <w:tbl>
                    <w:tblPr>
                      <w:tblStyle w:val="GridAccent"/>
                      <w:tblLook w:firstRow="1" w:noHBand="0"/>
                    </w:tblPr>
                    <w:tr><w:tc><w:p><w:r><w:t>Metric</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Score</w:t></w:r></w:p></w:tc></w:tr>
                    <w:tr><w:tc><w:p><w:r><w:t>Latency</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>12ms</w:t></w:r></w:p></w:tc></w:tr>
                  </w:tbl>
                </w:sdtContent>
              </w:sdt>
              <w:p>
                <w:pPr>
                  <w:sectPr>
                    <w:type w:val="continuous"/>
                    <w:pgSz w:w="12240" w:h="15840"/>
                    <w:cols w:num="2" w:space="720"/>
                  </w:sectPr>
                </w:pPr>
                <w:r><w:t>End of continuous columns.</w:t></w:r>
              </w:p>
              <w:p><w:r><w:t>Appendix Section</w:t></w:r><w:r><w:control/></w:r></w:p>
              <w:sectPr>
                <w:type w:val="nextPage"/>
                <w:pgSz w:w="12240" w:h="15840"/>
                <w:pgNumType w:start="4" w:fmt="lowerRoman"/>
              </w:sectPr>
            </w:body>
        </w:document>"#;

        let file = zip(&[
            ("_rels/.rels", rels),
            ("word/_rels/document.xml.rels", doc_rels),
            ("word/styles.xml", styles),
            ("word/settings.xml", settings),
            ("word/header1.xml", header1),
            ("word/comments.xml", comments),
            ("word/media/icon1.svg", svg_img),
            ("word/media/icon2.svg", svg_img),
            ("word/document.xml", document),
        ]);

        // 1) Default options (`include_comments = false`):
        // Continuous 1-col -> 2-col sections stay on page 0; `nextPage` Appendix starts on page 1
        // and inherits `header1.xml` with `pgNumType start=4 lowerRoman` -> `SecPage iv`!
        let doc = open(Arc::clone(&file), &test_options()).expect("opens DOCX");
        assert_eq!(
            doc.page_count(&CancelToken::new()).expect("pages"),
            2,
            "continuous section must stay on same page, nextPage section on page 2"
        );
        let all_text = collect_all_text(doc.as_ref());
        assert!(all_text.contains("RichCorp Header"), "got: {all_text}");
        assert!(all_text.contains("Executive Summary"), "got: {all_text}");
        assert!(all_text.contains("Two-Column Body"), "got: {all_text}");
        assert!(all_text.contains("BaseKanji"), "got: {all_text}");
        assert!(all_text.contains("kan"), "got: {all_text}");
        assert!(all_text.contains("GroupBoxText"), "got: {all_text}");
        assert!(all_text.contains("Metric"), "got: {all_text}");
        assert!(all_text.contains("12ms"), "got: {all_text}");
        assert!(
            all_text.contains("SecPage iv"),
            "appendix should inherit header1 and format page 4 as lowerRoman iv: {all_text}"
        );
        assert!(
            !all_text.contains("Verify figures."),
            "comments omitted when include_comments is false: {all_text}"
        );
        let warnings = doc.take_warnings();
        assert!(
            warnings.iter().any(|w| w.contains("ActiveX")),
            "expected diagnostic warning for ActiveX control, got: {warnings:?}"
        );

        // 2) With `include_comments = true`: comments chapter is appended and linked!
        let mut cm_opts = test_options();
        cm_opts.office.include_comments = true;
        let doc_cm = open(file, &cm_opts).expect("opens with comments");
        let cm_text = collect_all_text(doc_cm.as_ref());
        assert!(cm_text.contains("[c1]"), "got: {cm_text}");
        assert!(cm_text.contains("Verify figures."), "got: {cm_text}");
    }

    #[test]
    fn symbol_decoding_and_field_hyperlinks_work() {
        assert_eq!(decode_w_sym("Symbol", "F061"), Some('α'));
        assert_eq!(decode_w_sym("Symbol", "F0B1"), Some('±'));
        assert_eq!(decode_w_sym("Wingdings", "F0FC"), Some('✓'));
        assert_eq!(decode_w_sym("Calibri", "20AC"), Some('€'));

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

    #[test]
    fn docx_html_verifies_tracked_markup_tblstylepr_leaders_ole_and_group_images() {
        let doc_rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rIdS" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
            <Relationship Id="rIdImg1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/one.svg"/>
            <Relationship Id="rIdImg2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/two.svg"/>
            <Relationship Id="rIdOle" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/ole.svg"/>
        </Relationships>"#;
        let styles_xml =
            br#"<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:style w:type="table" w:styleId="GridAccent">
              <w:tblStylePr w:type="firstRow">
                <w:rPr><w:b/><w:color w:val="FFFFFF"/></w:rPr>
                <w:tcPr><w:shd w:val="clear" w:fill="2F5597"/></w:tcPr>
              </w:tblStylePr>
              <w:tblStylePr w:type="band1Horz">
                <w:tcPr><w:shd w:val="clear" w:fill="D9E2F3"/></w:tcPr>
              </w:tblStylePr>
            </w:style>
        </w:styles>"#;
        let svg_img = br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><rect width="16" height="16"/></svg>"#;
        let doc_xml = br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
            xmlns:v="urn:schemas-microsoft-com:vml"
            xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:wpg="http://schemas.openxmlformats.org/office/word/2010/wordprocessingGroup"
            xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture">
            <w:body>
              <w:p>
                <w:ins><w:r><w:t>NewText</w:t></w:r></w:ins>
                <w:del><w:r><w:delText>OldText</w:delText></w:r></w:del>
                <w:r><w:ptab w:alignment="right" w:leader="hyphen"/></w:r>
                <w:ruby><w:rt><w:r><w:t>rt</w:t></w:r></w:rt><w:rubyBase><w:r><w:t>base</w:t></w:r></w:rubyBase></w:ruby>
                <w:r><w:object><v:shape style="width:30pt;height:20pt"><v:imagedata r:id="rIdOle"/></v:shape></w:object></w:r>
                <w:r><w:drawing><wp:inline><a:graphic><a:graphicData uri="http://schemas.microsoft.com/office/word/2010/wordprocessingGroup">
                  <wpg:wgp>
                    <pic:pic><pic:blipFill><a:blip r:embed="rIdImg1"/></pic:blipFill></pic:pic>
                    <pic:pic><pic:blipFill><a:blip r:embed="rIdImg2"/></pic:blipFill></pic:pic>
                  </wpg:wgp>
                </a:graphicData></a:graphic></wp:inline></w:drawing></w:r>
              </w:p>
              <w:tbl>
                <w:tblPr><w:tblStyle w:val="GridAccent"/><w:tblLook w:firstRow="1" w:noHBand="0"/></w:tblPr>
                <w:tr><w:tc><w:p><w:r><w:t>H1</w:t></w:r></w:p></w:tc></w:tr>
                <w:tr><w:tc><w:p><w:r><w:t>R1</w:t></w:r></w:p></w:tc></w:tr>
              </w:tbl>
            </w:body>
        </w:document>"#;

        let file = zip(&[
            ("word/_rels/document.xml.rels", doc_rels),
            ("word/styles.xml", styles_xml),
            ("word/media/one.svg", svg_img),
            ("word/media/two.svg", svg_img),
            ("word/media/ole.svg", svg_img),
            ("word/document.xml", doc_xml),
        ]);
        let pkg = Package::open(file, &OpenOptions::default()).expect("pkg");
        let rels = pkg.relationships("word/document.xml");
        let theme = Theme::default();
        let styles = Styles::read(&pkg, "word/styles.xml", &theme);
        let numbering = Numbering::default();
        let bookmarks = HashMap::new();
        let mut counters = ListCounters::default();
        let (mut fns, mut sec_fns, mut ens, mut cms, mut toc) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut hid = 0_usize;
        let mut ctx = RenderCtx {
            package: &pkg,
            rels: &rels,
            theme: &theme,
            styles: &styles,
            numbering: &numbering,
            bookmarks: &bookmarks,
            tracked: TrackedChanges::Show,
            include_comments: false,
            in_deleted_block: false,
            cell_override: None,
            page_fields: None,
            counters: &mut counters,
            used_footnotes: &mut fns,
            section_footnotes: &mut sec_fns,
            used_endnotes: &mut ens,
            used_comments: &mut cms,
            toc: &mut toc,
            heading_id: &mut hid,
            blocks_left: MAX_BLOCKS,
        };
        let parsed = pkg.xml("word/document.xml").expect("doc xml");
        let body = parsed.root().and_then(|r| r.child("body")).expect("body");
        let mut out = String::new();
        for node in body.elements() {
            ctx.render_block(node, "text/sec0.xhtml", &mut out, 0);
        }

        assert!(
            out.contains("<ins class=\"tracked\">NewText</ins>"),
            "got: {out}"
        );
        assert!(
            out.contains("<del class=\"tracked\">OldText</del>"),
            "got: {out}"
        );
        assert!(
            out.contains("0.75pt dashed currentColor"),
            "ptab hyphen leader missing: {out}"
        );
        assert!(
            out.contains("<ruby><rb>base</rb><rt>rt</rt></ruby>"),
            "ruby order wrong: {out}"
        );
        assert!(
            out.contains("/word/media/ole.svg"),
            "OLE preview image missing: {out}"
        );
        assert!(
            out.contains("/word/media/one.svg") && out.contains("/word/media/two.svg"),
            "all wpg:wgp group images must render: {out}"
        );
        assert!(
            out.contains("background-color:#2f5597;"),
            "firstRow shading missing: {out}"
        );
        assert!(
            out.contains("color:#ffffff;font-weight:bold;"),
            "firstRow text style missing: {out}"
        );
        assert!(
            out.contains("background-color:#d9e2f3;"),
            "band1Horz shading missing: {out}"
        );
    }

    #[test]
    fn docx_footnotes_render_on_citing_page_while_endnotes_stay_at_end() {
        let rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
        </Relationships>"#;
        let doc_rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rIdF" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footnotes" Target="footnotes.xml"/>
            <Relationship Id="rIdE" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/endnotes" Target="endnotes.xml"/>
        </Relationships>"#;
        let footnotes = br#"<w:footnotes xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:footnote w:type="separator" w:id="-1"><w:p/></w:footnote>
            <w:footnote w:id="1"><w:p><w:r><w:t>SamePageDocxFootnote</w:t></w:r></w:p></w:footnote>
        </w:footnotes>"#;
        let endnotes =
            br#"<w:endnotes xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:endnote w:id="1"><w:p><w:r><w:t>TrailingDocxEndnote</w:t></w:r></w:p></w:endnote>
        </w:endnotes>"#;
        let document =
            br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
            <w:body>
              <w:p>
                <w:r><w:t>First page claim</w:t></w:r>
                <w:r><w:footnoteReference w:id="1"/></w:r>
                <w:r><w:endnoteReference w:id="1"/></w:r>
              </w:p>
              <w:p><w:r><w:br w:type="page"/><w:t>Second page paragraph</w:t></w:r></w:p>
              <w:sectPr><w:pgSz w:w="8640" w:h="6480"/></w:sectPr>
            </w:body>
        </w:document>"#;

        let file = zip(&[
            ("_rels/.rels", rels),
            ("word/_rels/document.xml.rels", doc_rels),
            ("word/footnotes.xml", footnotes),
            ("word/endnotes.xml", endnotes),
            ("word/document.xml", document),
        ]);
        let doc = open(file, &test_options()).expect("opens DOCX");
        let pages = doc.page_count(&CancelToken::new()).expect("pages");
        assert_eq!(
            pages, 3,
            "page 0, page 1 after page break, and page 2 endnotes"
        );

        let text_on = |p: usize| {
            let list = doc
                .display_list(p, &PageOptions::default())
                .expect("renders page");
            let mut out = String::new();
            for event in list.events() {
                if let Event::FillText { text, .. } = event {
                    for span in &text.spans {
                        out.push_str(span.text());
                    }
                    out.push(' ');
                }
            }
            out
        };
        let p0 = text_on(0);
        let p1 = text_on(1);
        let p2 = text_on(2);
        assert!(p0.contains("First page claim"), "p0: {p0}");
        assert!(
            p0.contains("SamePageDocxFootnote"),
            "footnote must appear on citing page 0: {p0}"
        );
        assert!(!p0.contains("TrailingDocxEndnote"), "p0: {p0}");
        assert!(p1.contains("Second page paragraph"), "p1: {p1}");
        assert!(!p1.contains("SamePageDocxFootnote"), "p1: {p1}");
        assert!(
            p2.contains("TrailingDocxEndnote") && !p2.contains("SamePageDocxFootnote"),
            "endnote stays in trailing notes chapter without duplicating footnote: {p2}"
        );
    }
}
