//! `FictionBook` 2 (`.fb2` and zipped `.fb2.zip`).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_core::DocumentFormat;
use rupdf_core::archive::{self, ArchiveError, MemoryArchive};
use rupdf_core::xml::{Document, Node, NodeKind, escape_attribute};
use rupdf_display::{MetadataKey, PagedDocument};

use super::base64;
use super::markup::{self, address, identifier, push_text, squeeze};
use crate::html::{Book, Chapter, HtmlSource, TocEntry};
use crate::{OpenOptions, ReflowError};

/// Deepest nesting of `<section>` elements rendered.
const MAX_SECTION_DEPTH: usize = 64;
/// Most `<binary>` entries decoded from one file.
const MAX_BINARIES: usize = 16_384;
/// Most entries placed in the table of contents.
const MAX_TOC_ENTRIES: usize = 200_000;

/// Default style sheet for `FictionBook` 2 documents.
const STYLE: &str = "body { font-family: serif; line-height: 1.45; }
p { margin: 0 0 0.45em 0; text-indent: 1.4em; text-align: justify; }
h1, h2, h3, h4, h5, h6 { text-align: center; text-indent: 0; margin: 1em 0 0.5em 0; break-after: avoid; }
p.subtitle { text-align: center; text-indent: 0; font-weight: bold; margin: 0.8em 0 0.5em 0; }
blockquote.epigraph { margin: 0.6em 1em 0.8em 30%; font-style: italic; }
blockquote.cite { margin: 0.6em 1.5em; }
p.text-author { text-align: right; text-indent: 0; font-style: italic; margin-top: 0.2em; }
div.poem { margin: 0.8em 2em; }
div.stanza { margin-bottom: 0.8em; }
p.verse { margin: 0; text-indent: 0; text-align: left; }
p.empty-line { height: 0.9em; margin: 0; text-indent: 0; }
div.image { text-align: center; margin: 0.8em 0; }
div.image img { max-width: 100%; max-height: 100%; }
table { border-collapse: collapse; margin: 0.8em auto; }
th, td { border: 1px solid #999; padding: 3pt 5pt; }
a.note-ref { text-decoration: none; }
div.annotation { margin: 0.8em 1em; font-style: italic; }";

/// Opens a `FictionBook` 2 file, either raw XML or wrapped in a ZIP archive (`.fb2.zip`).
///
/// # Errors
///
/// Returns [`ReflowError::Corrupt`] if no `FictionBook` root or body can be found,
/// [`ReflowError::Encrypted`] if a ZIP wrapper is password-protected, or
/// [`ReflowError::LimitExceeded`] when the unpacked XML or embedded images exceed limits.
pub fn open(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<dyn PagedDocument>, ReflowError> {
    let xml_bytes = unpack_fb2(data, options)?;
    if xml_bytes.len() > options.limits.max_decoded_stream {
        return Err(ReflowError::LimitExceeded("FB2 document"));
    }
    let document = Document::parse_lenient(&xml_bytes);
    if let Some(warning) = document.warnings().first() {
        options.diagnostics.warn(format!("fb2: {warning}"));
    }
    let root = document
        .root()
        .filter(|root| root.matches("FictionBook"))
        .ok_or(ReflowError::Corrupt("missing FictionBook root element"))?;

    let (binaries, binary_archive) = extract_binaries(root, options);
    let metadata = read_metadata(root);
    let language = metadata
        .iter()
        .find(|(key, _)| *key == MetadataKey::Language)
        .map(|(_, value)| value.as_str());
    let title = metadata
        .iter()
        .find(|(key, _)| *key == MetadataKey::Title)
        .map(|(_, value)| value.as_str())
        .unwrap_or("");

    let mut stylesheets = vec![STYLE.to_owned()];
    for node in root.elements().filter(|node| node.matches("stylesheet")) {
        let kind = node.attr("type").unwrap_or("text/css");
        if kind.eq_ignore_ascii_case("text/css") {
            let css = node.text();
            if !css.trim().is_empty() {
                stylesheets.push(css);
            }
        }
    }

    let bodies: Vec<Node<'_>> = root
        .elements()
        .filter(|node| node.matches("body"))
        .collect();
    if bodies.is_empty() {
        return Err(ReflowError::Corrupt("the FB2 book has no body"));
    }

    // Plan chapters first so every cross-chapter `#id` link resolves to the exact chapter path.
    let mut plans: Vec<ChapterPlan<'_>> = Vec::new();
    for (body_index, &body) in bodies.iter().enumerate() {
        let name = body.attr("name").unwrap_or("");
        let is_notes = name.eq_ignore_ascii_case("notes") || name.eq_ignore_ascii_case("comments");
        let sections: Vec<Node<'_>> = body
            .elements()
            .filter(|node| node.matches("section"))
            .collect();
        if !is_notes && body_index == 0 && !sections.is_empty() {
            // Emit any leading body title/epigraph/image before the first section.
            let has_preamble = body.elements().any(|node| !node.matches("section"));
            if has_preamble {
                let path = format!("text/ch{}.xhtml", plans.len());
                plans.push(ChapterPlan {
                    path,
                    kind: PlanKind::BodyPreamble(body),
                });
            }
            for section in sections {
                let path = format!("text/ch{}.xhtml", plans.len());
                plans.push(ChapterPlan {
                    path,
                    kind: PlanKind::Section(section),
                });
            }
        } else {
            let path = if is_notes {
                format!("text/notes{body_index}.xhtml")
            } else {
                format!("text/body{body_index}.xhtml")
            };
            plans.push(ChapterPlan {
                path,
                kind: PlanKind::WholeBody(body),
            });
        }
    }

    let mut id_map: HashMap<String, String> = HashMap::new();
    for plan in &plans {
        match plan.kind {
            PlanKind::Section(node) | PlanKind::WholeBody(node) => {
                collect_ids(node, &plan.path, &mut id_map);
            }
            PlanKind::BodyPreamble(body) => {
                for child in body.elements().filter(|child| !child.matches("section")) {
                    collect_ids(child, &plan.path, &mut id_map);
                }
            }
        }
    }

    let mut chapters: Vec<Chapter> = Vec::with_capacity(plans.len() + 1);
    if let Some(cover_href) = find_cover_image(root)
        && let Some(binary_path) = resolve_binary(&cover_href, &binaries)
    {
        let content = format!(
            "<div class=\"image\"><img src=\"{}\" alt=\"{}\" style=\"max-width:100%;max-height:100%\"/></div>",
            escape_attribute(&address(binary_path)),
            escape_attribute(title),
        );
        let mut source = HtmlSource::xhtml(
            markup::document(title, language, "", &content),
            "text/cover.xhtml",
        );
        source.css = stylesheets.clone();
        chapters.push(Chapter::new(source));
    }

    let mut toc: Vec<TocEntry> = Vec::new();
    let mut toc_left = MAX_TOC_ENTRIES;
    let mut sec_counter = 0_usize;
    let ctx = RenderContext {
        binaries: &binaries,
        id_map: &id_map,
    };

    for plan in &plans {
        let mut html_body = String::new();
        match plan.kind {
            PlanKind::BodyPreamble(body) => {
                if let Some(id) = body.attr("id") {
                    let _ = write!(
                        html_body,
                        "<a id=\"{}\"></a>",
                        escape_attribute(&safe_id(id))
                    );
                }
                for child in body.elements().filter(|child| !child.matches("section")) {
                    ctx.render_block(child, &mut html_body, 1);
                }
            }
            PlanKind::Section(section) => {
                let mut sink = SectionSink {
                    out: &mut html_body,
                    chapter_path: &plan.path,
                    toc_left: &mut toc_left,
                    sec_counter: &mut sec_counter,
                };
                ctx.render_section(section, 1, &mut toc, &mut sink);
            }
            PlanKind::WholeBody(body) => {
                let body_title = body
                    .child("title")
                    .map(|t| squeeze(&t.text()))
                    .filter(|t| !t.is_empty())
                    .or_else(|| body.attr("name").map(str::to_owned));
                let mut children_toc = Vec::new();
                if let Some(id) = body.attr("id") {
                    let _ = write!(
                        html_body,
                        "<a id=\"{}\"></a>",
                        escape_attribute(&safe_id(id))
                    );
                }
                for child in body.elements() {
                    if child.matches("section") {
                        let mut sink = SectionSink {
                            out: &mut html_body,
                            chapter_path: &plan.path,
                            toc_left: &mut toc_left,
                            sec_counter: &mut sec_counter,
                        };
                        ctx.render_section(child, 2, &mut children_toc, &mut sink);
                    } else {
                        ctx.render_block(child, &mut html_body, 1);
                    }
                }
                if toc_left > 0
                    && let Some(label) = body_title
                {
                    toc_left -= 1;
                    toc.push(TocEntry {
                        title: label,
                        href: Some(address(&plan.path)),
                        collapsed: true,
                        children: children_toc,
                    });
                }
            }
        }
        let mut source = HtmlSource::xhtml(
            markup::document(title, language, "", &html_body),
            plan.path.clone(),
        );
        source.css = stylesheets.clone();
        chapters.push(Chapter::new(source));
    }

    let mut builder = Book::builder(DocumentFormat::Fb2)
        .chapters(chapters)
        .resources(Arc::new(binary_archive))
        .toc(toc);
    for (key, value) in metadata {
        builder = builder.metadata(key, value);
    }
    Ok(Arc::new(builder.build(options)))
}

enum PlanKind<'doc> {
    BodyPreamble(Node<'doc>),
    Section(Node<'doc>),
    WholeBody(Node<'doc>),
}

struct ChapterPlan<'doc> {
    path: String,
    kind: PlanKind<'doc>,
}

/// Unpacks a `.fb2.zip` container if `data` starts with a ZIP signature; otherwise returns raw bytes.
fn unpack_fb2(data: Arc<[u8]>, options: &OpenOptions) -> Result<Arc<[u8]>, ReflowError> {
    if !(data.starts_with(b"PK\x03\x04") || data.starts_with(b"PK\x05\x06")) {
        return Ok(data);
    }
    let archive = match archive::open(data) {
        Ok(archive) => archive,
        Err(ArchiveError::Encrypted { .. }) => return Err(ReflowError::Encrypted),
        Err(error) => return Err(error.into()),
    };
    let names = archive.names();
    let target = names
        .iter()
        .find(|name| name.to_ascii_lowercase().ends_with(".fb2"))
        .or_else(|| {
            names
                .iter()
                .find(|name| name.to_ascii_lowercase().ends_with(".xml"))
        })
        .or_else(|| names.first())
        .ok_or(ReflowError::Corrupt("the FB2 archive is empty"))?;
    let bytes = match archive.read(target, options.limits.max_decoded_stream) {
        Ok(bytes) => bytes,
        Err(ArchiveError::Encrypted { .. }) => return Err(ReflowError::Encrypted),
        Err(ArchiveError::TooLarge { .. }) => {
            return Err(ReflowError::LimitExceeded("unpacked FB2 document"));
        }
        Err(ArchiveError::Damaged {
            partial, reason, ..
        }) if !partial.is_empty() => {
            options
                .diagnostics
                .warn(format!("fb2 archive entry damaged: {reason}"));
            partial
        }
        Err(error) => return Err(error.into()),
    };
    Ok(bytes.into())
}

/// Decodes `<binary>` base64 attachments into a [`MemoryArchive`].
fn extract_binaries(
    root: Node<'_>,
    options: &OpenOptions,
) -> (HashMap<String, String>, MemoryArchive) {
    let mut map = HashMap::new();
    let mut archive = MemoryArchive::new();
    let mut total_bytes = 0_usize;
    let limit = options.limits.max_decoded_stream;

    for (index, node) in root
        .elements()
        .filter(|node| node.matches("binary"))
        .take(MAX_BINARIES)
        .enumerate()
    {
        let Some(id) = node.attr("id").map(str::trim).filter(|id| !id.is_empty()) else {
            continue;
        };
        let decoded = base64(&node.text());
        total_bytes = total_bytes.saturating_add(decoded.len());
        if total_bytes > limit {
            options
                .diagnostics
                .warn("FB2 embedded images exceeded memory limit; remaining images skipped");
            break;
        }
        let path = format!("binary/{index}_{}", identifier("", id));
        archive.insert(&path, decoded);
        map.entry(id.to_owned()).or_insert_with(|| path.clone());
        map.entry(id.to_ascii_lowercase()).or_insert(path);
    }
    (map, archive)
}

fn resolve_binary<'a>(href: &str, binaries: &'a HashMap<String, String>) -> Option<&'a str> {
    let key = href.trim().trim_start_matches('#');
    binaries
        .get(key)
        .or_else(|| binaries.get(&key.to_ascii_lowercase()))
        .map(String::as_str)
}

fn find_cover_image(root: Node<'_>) -> Option<String> {
    let cover = root
        .child("description")?
        .child("title-info")?
        .child("coverpage")?
        .find("image")?;
    href_of(cover).map(str::to_owned)
}

fn href_of(node: Node<'_>) -> Option<&str> {
    node.attr("l:href")
        .or_else(|| node.attr("xlink:href"))
        .or_else(|| node.attr("href"))
        .or_else(|| {
            node.attributes()
                .find(|attr| attr.local_name() == "href")
                .map(|attr| attr.value())
        })
}

fn safe_id(raw: &str) -> String {
    identifier("fb2-", raw)
}

fn collect_ids(node: Node<'_>, chapter_path: &str, out: &mut HashMap<String, String>) {
    if let Some(id) = node.attr("id").map(str::trim).filter(|id| !id.is_empty()) {
        out.entry(id.to_owned())
            .or_insert_with(|| format!("{}#{}", address(chapter_path), safe_id(id)));
    }
    for descendant in node.descendants().filter(|n| n.is_element()) {
        if let Some(id) = descendant
            .attr("id")
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            out.entry(id.to_owned())
                .or_insert_with(|| format!("{}#{}", address(chapter_path), safe_id(id)));
        }
    }
}

fn read_metadata(root: Node<'_>) -> Vec<(MetadataKey, String)> {
    let mut metadata = vec![(MetadataKey::Format, "FictionBook 2".to_owned())];
    let Some(description) = root.child("description") else {
        return metadata;
    };
    if let Some(info) = description.child("title-info") {
        if let Some(title) = info
            .child("book-title")
            .map(|n| squeeze(&n.text()))
            .filter(|t| !t.is_empty())
        {
            metadata.push((MetadataKey::Title, title));
        }
        let authors: Vec<String> = info
            .elements()
            .filter(|n| n.matches("author"))
            .filter_map(format_author)
            .collect();
        if !authors.is_empty() {
            metadata.push((MetadataKey::Author, authors.join(", ")));
        }
        if let Some(annotation) = info
            .child("annotation")
            .map(|n| squeeze(&n.text()))
            .filter(|t| !t.is_empty())
        {
            metadata.push((MetadataKey::Subject, annotation));
        }
        let mut keywords: Vec<String> = info
            .elements()
            .filter(|n| n.matches("genre"))
            .map(|n| squeeze(&n.text()))
            .filter(|t| !t.is_empty())
            .collect();
        if let Some(kw) = info
            .child("keywords")
            .map(|n| squeeze(&n.text()))
            .filter(|t| !t.is_empty())
        {
            keywords.push(kw);
        }
        if !keywords.is_empty() {
            metadata.push((MetadataKey::Keywords, keywords.join(", ")));
        }
        if let Some(lang) = info
            .child("lang")
            .map(|n| squeeze(&n.text()))
            .filter(|t| !t.is_empty())
        {
            metadata.push((MetadataKey::Language, lang));
        }
        if let Some(date) = info
            .child("date")
            .and_then(|n| {
                n.attr("value")
                    .map(str::to_owned)
                    .or_else(|| Some(squeeze(&n.text())))
            })
            .filter(|t| !t.is_empty())
        {
            metadata.push((MetadataKey::CreationDate, date));
        }
    }
    if let Some(doc_info) = description.child("document-info")
        && let Some(prog) = doc_info
            .child("program-used")
            .map(|n| squeeze(&n.text()))
            .filter(|t| !t.is_empty())
    {
        metadata.push((MetadataKey::Creator, prog));
    }
    if let Some(pub_info) = description.child("publish-info")
        && let Some(publisher) = pub_info
            .child("publisher")
            .map(|n| squeeze(&n.text()))
            .filter(|t| !t.is_empty())
    {
        metadata.push((MetadataKey::Producer, publisher));
    }
    metadata
}

fn format_author(node: Node<'_>) -> Option<String> {
    let parts: Vec<String> = ["first-name", "middle-name", "last-name"]
        .into_iter()
        .filter_map(|tag| node.child(tag).map(|n| squeeze(&n.text())))
        .filter(|s| !s.is_empty())
        .collect();
    if !parts.is_empty() {
        return Some(parts.join(" "));
    }
    node.child("nickname")
        .map(|n| squeeze(&n.text()))
        .filter(|s| !s.is_empty())
}

struct RenderContext<'a> {
    binaries: &'a HashMap<String, String>,
    id_map: &'a HashMap<String, String>,
}

struct SectionSink<'a> {
    out: &'a mut String,
    chapter_path: &'a str,
    toc_left: &'a mut usize,
    sec_counter: &'a mut usize,
}

impl RenderContext<'_> {
    fn render_section(
        &self,
        section: Node<'_>,
        depth: usize,
        toc: &mut Vec<TocEntry>,
        sink: &mut SectionSink<'_>,
    ) {
        if depth > MAX_SECTION_DEPTH {
            return;
        }
        *sink.sec_counter += 1;
        let section_id = section
            .attr("id")
            .map(safe_id)
            .unwrap_or_else(|| format!("sec_{}", *sink.sec_counter));
        let _ = write!(
            sink.out,
            "<section id=\"{}\">",
            escape_attribute(&section_id)
        );
        let mut title_text = None;
        let mut child_toc = Vec::new();
        for child in section.elements() {
            if child.matches("title") {
                let text = squeeze(&child.text());
                if title_text.is_none() && !text.is_empty() {
                    title_text = Some(text);
                }
                self.render_title(child, sink.out, depth);
            } else if child.matches("section") {
                self.render_section(child, depth + 1, &mut child_toc, sink);
            } else {
                self.render_block(child, sink.out, depth);
            }
        }
        sink.out.push_str("</section>");

        if let Some(title) = title_text {
            if *sink.toc_left > 0 {
                *sink.toc_left -= 1;
                toc.push(TocEntry {
                    title,
                    href: Some(format!("{}#{section_id}", address(sink.chapter_path))),
                    collapsed: depth > 1,
                    children: child_toc,
                });
            }
        } else {
            toc.extend(child_toc);
        }
    }

    fn render_title(&self, title: Node<'_>, out: &mut String, depth: usize) {
        let level = depth.clamp(1, 6);
        let _ = write!(out, "<h{level}");
        if let Some(id) = title.attr("id") {
            let _ = write!(out, " id=\"{}\"", escape_attribute(&safe_id(id)));
        }
        out.push('>');
        let mut first = true;
        for child in title.children() {
            match child.kind() {
                NodeKind::Element if child.matches("p") => {
                    if !first {
                        out.push_str("<br/>");
                    }
                    first = false;
                    self.render_inlines(child, out, 0);
                }
                NodeKind::Element if child.matches("empty-line") => {
                    out.push_str("<br/>");
                }
                NodeKind::Element => self.render_inline(child, out, 0),
                NodeKind::Text | NodeKind::CData => {
                    let t = child.value().unwrap_or_default();
                    if !t.trim().is_empty() {
                        push_text(out, t);
                    }
                }
                _ => {}
            }
        }
        let _ = write!(out, "</h{level}>");
    }

    fn render_block(&self, node: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_SECTION_DEPTH {
            return;
        }
        let id_attr = node
            .attr("id")
            .map(|id| format!(" id=\"{}\"", escape_attribute(&safe_id(id))))
            .unwrap_or_default();
        match node.local_name() {
            "title" => self.render_title(node, out, depth),
            "p" => {
                let _ = write!(out, "<p{id_attr}>");
                self.render_inlines(node, out, 0);
                out.push_str("</p>");
            }
            "subtitle" => {
                let _ = write!(out, "<p class=\"subtitle\"{id_attr}>");
                self.render_inlines(node, out, 0);
                out.push_str("</p>");
            }
            "empty-line" => out.push_str("<p class=\"empty-line\">&#160;</p>"),
            "epigraph" => {
                let _ = write!(out, "<blockquote class=\"epigraph\"{id_attr}>");
                for child in node.elements() {
                    self.render_block(child, out, depth + 1);
                }
                out.push_str("</blockquote>");
            }
            "cite" => {
                let _ = write!(out, "<blockquote class=\"cite\"{id_attr}>");
                for child in node.elements() {
                    self.render_block(child, out, depth + 1);
                }
                out.push_str("</blockquote>");
            }
            "annotation" => {
                let _ = write!(out, "<div class=\"annotation\"{id_attr}>");
                for child in node.elements() {
                    self.render_block(child, out, depth + 1);
                }
                out.push_str("</div>");
            }
            "text-author" => {
                let _ = write!(out, "<p class=\"text-author\"{id_attr}>");
                self.render_inlines(node, out, 0);
                out.push_str("</p>");
            }
            "poem" => {
                let _ = write!(out, "<div class=\"poem\"{id_attr}>");
                for child in node.elements() {
                    self.render_block(child, out, depth + 1);
                }
                out.push_str("</div>");
            }
            "stanza" => {
                let _ = write!(out, "<div class=\"stanza\"{id_attr}>");
                for child in node.elements() {
                    self.render_block(child, out, depth + 1);
                }
                out.push_str("</div>");
            }
            "v" => {
                let _ = write!(out, "<p class=\"verse\"{id_attr}>");
                self.render_inlines(node, out, 0);
                out.push_str("</p>");
            }
            "date" => {
                let _ = write!(out, "<p class=\"text-author\"{id_attr}>");
                self.render_inlines(node, out, 0);
                out.push_str("</p>");
            }
            "image" => {
                if let Some(href) = href_of(node)
                    && let Some(path) = resolve_binary(href, self.binaries)
                {
                    let alt = node.attr("alt").unwrap_or("");
                    let _ = write!(
                        out,
                        "<div class=\"image\"{id_attr}><img src=\"{}\" alt=\"{}\"/>",
                        escape_attribute(&address(path)),
                        escape_attribute(alt)
                    );
                    if let Some(caption) = node.attr("title").filter(|t| !t.is_empty()) {
                        out.push_str("<p class=\"subtitle\">");
                        push_text(out, caption);
                        out.push_str("</p>");
                    }
                    out.push_str("</div>");
                }
            }
            "table" => self.render_table(node, out, depth + 1),
            _ => {
                for child in node.elements() {
                    self.render_block(child, out, depth + 1);
                }
            }
        }
    }

    fn render_table(&self, table: Node<'_>, out: &mut String, depth: usize) {
        out.push_str("<table>");
        for row in table.elements().filter(|n| n.matches("tr")) {
            out.push_str("<tr>");
            for cell in row
                .elements()
                .filter(|n| n.matches("td") || n.matches("th"))
            {
                let tag = if cell.matches("th") { "th" } else { "td" };
                let _ = write!(out, "<{tag}");
                if let Some(span) = cell
                    .attr("colspan")
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|&n| n > 1 && n <= 1024)
                {
                    let _ = write!(out, " colspan=\"{span}\"");
                }
                if let Some(span) = cell
                    .attr("rowspan")
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|&n| n > 1 && n <= 1024)
                {
                    let _ = write!(out, " rowspan=\"{span}\"");
                }
                let mut style = String::new();
                if let Some(align) = cell.attr("align")
                    && matches!(align, "left" | "center" | "right" | "justify")
                {
                    let _ = write!(style, "text-align:{align};");
                }
                if let Some(valign) = cell.attr("valign")
                    && matches!(valign, "top" | "middle" | "bottom")
                {
                    let _ = write!(style, "vertical-align:{valign};");
                }
                if !style.is_empty() {
                    let _ = write!(out, " style=\"{style}\"");
                }
                out.push('>');
                self.render_inlines(cell, out, depth);
                let _ = write!(out, "</{tag}>");
            }
            out.push_str("</tr>");
        }
        out.push_str("</table>");
    }

    fn render_inlines(&self, node: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_SECTION_DEPTH {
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

    fn render_inline(&self, node: Node<'_>, out: &mut String, depth: usize) {
        if depth > MAX_SECTION_DEPTH {
            push_text(out, &node.text());
            return;
        }
        match node.local_name() {
            "emphasis" => {
                out.push_str("<em>");
                self.render_inlines(node, out, depth);
                out.push_str("</em>");
            }
            "strong" => {
                out.push_str("<strong>");
                self.render_inlines(node, out, depth);
                out.push_str("</strong>");
            }
            "strikethrough" => {
                out.push_str("<del>");
                self.render_inlines(node, out, depth);
                out.push_str("</del>");
            }
            "sub" => {
                out.push_str("<sub>");
                self.render_inlines(node, out, depth);
                out.push_str("</sub>");
            }
            "sup" => {
                out.push_str("<sup>");
                self.render_inlines(node, out, depth);
                out.push_str("</sup>");
            }
            "code" => {
                out.push_str("<code>");
                self.render_inlines(node, out, depth);
                out.push_str("</code>");
            }
            "a" => {
                let is_note = node.attr("type") == Some("note");
                let target = href_of(node).map(|href| {
                    if let Some(id) = href.strip_prefix('#') {
                        self.id_map
                            .get(id)
                            .cloned()
                            .unwrap_or_else(|| format!("#{}", safe_id(id)))
                    } else {
                        href.to_owned()
                    }
                });
                if is_note {
                    out.push_str("<sup>");
                }
                match target {
                    Some(href) => {
                        let class = if is_note { " class=\"note-ref\"" } else { "" };
                        let _ = write!(out, "<a{class} href=\"{}\">", escape_attribute(&href));
                        self.render_inlines(node, out, depth);
                        out.push_str("</a>");
                    }
                    None => self.render_inlines(node, out, depth),
                }
                if is_note {
                    out.push_str("</sup>");
                }
            }
            "image" => {
                if let Some(href) = href_of(node)
                    && let Some(path) = resolve_binary(href, self.binaries)
                {
                    let alt = node.attr("alt").unwrap_or("");
                    let _ = write!(
                        out,
                        "<img src=\"{}\" alt=\"{}\"/>",
                        escape_attribute(&address(path)),
                        escape_attribute(alt)
                    );
                }
            }
            _ => self.render_inlines(node, out, depth),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::package::testing::zip;
    use super::*;

    const SAMPLE_FB2: &[u8] = br##"<?xml version="1.0" encoding="utf-8"?>
<FictionBook xmlns="http://www.gribuser.ru/xml/fictionbook/2.0" xmlns:l="http://www.w3.org/1999/xlink">
  <description>
    <title-info>
      <genre>sf</genre>
      <author><first-name>Ivan</first-name><last-name>Petrov</last-name></author>
      <book-title>Star Voyage</book-title>
      <coverpage><image l:href="#cover.png"/></coverpage>
      <lang>en</lang>
    </title-info>
  </description>
  <body>
    <section id="s1">
      <title><p>Chapter 1</p></title>
      <p>Hello <emphasis>world</emphasis><a l:href="#n1" type="note">[1]</a>.</p>
      <section id="s1_1">
        <title><p>Part A</p></title>
        <poem><stanza><v>Line one</v></stanza></poem>
      </section>
    </section>
  </body>
  <body name="notes">
    <title><p>Notes</p></title>
    <section id="n1"><title><p>1</p></title><p>First footnote.</p></section>
  </body>
  <binary id="cover.png" content-type="image/png">iVBORw0KGgo=</binary>
</FictionBook>"##;

    #[test]
    fn fb2_reads_metadata_outline_cover_and_notes() {
        let doc = open(SAMPLE_FB2.into(), &OpenOptions::default()).expect("opens FB2");
        assert_eq!(doc.format(), DocumentFormat::Fb2);
        assert_eq!(
            doc.metadata(MetadataKey::Title).as_deref(),
            Some("Star Voyage")
        );
        assert_eq!(
            doc.metadata(MetadataKey::Author).as_deref(),
            Some("Ivan Petrov")
        );
        assert_eq!(doc.metadata(MetadataKey::Language).as_deref(), Some("en"));
        let outline = doc.outline();
        assert_eq!(outline.len(), 2);
        assert_eq!(outline[0].title, "Chapter 1");
        assert_eq!(outline[0].children[0].title, "Part A");
        assert_eq!(outline[1].title, "Notes");
    }

    #[test]
    fn zipped_fb2_opens() {
        let zipped = zip(&[("book.fb2", SAMPLE_FB2)]);
        let doc = open(zipped, &OpenOptions::default()).expect("opens fb2.zip");
        assert_eq!(
            doc.metadata(MetadataKey::Title).as_deref(),
            Some("Star Voyage")
        );
    }

    #[test]
    fn non_fb2_xml_is_refused() {
        let result = open(b"<other/>".as_slice().into(), &OpenOptions::default());
        assert!(matches!(result, Err(ReflowError::Corrupt(_))));
    }
}
