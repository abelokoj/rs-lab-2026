//! Electronic Publication (`.epub`, W3C EPUB 3.3) writer.
//!
//! Splits content into chapters at headings, embeds deduplicated images and styles, preserves
//! rich inline formatting, lists, tables with merged cells, RTL text, and generates EPUB 3
//! navigation (`nav.xhtml` with TOC and page-list) alongside EPUB 2 NCX (`toc.ncx`).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write;

use rupdf_codec::crypto::sha256;
use rupdf_core::ColorRgba8;
use rupdf_core::number::format_real_f32 as num;
use rupdf_core::options::Options;
use rupdf_core::xml::{escape_attribute, escape_text};
use rupdf_display::{DisplayList, Link};
use rupdf_stext::{
    Block, BlockContent, ImageBlock, StextOptions, Style, Table, TextBlock, TextPage, TextRole,
};

use super::common::{
    ImageStore, ListMarker, ResolvedLink, Run, build_runs, detect_list_marker, doc_language,
    doc_title, extract_page, hex_hash, is_rtl_chars, modified_timestamp, running_chars,
    take_semantic_stext,
};
use crate::pages::{Context, DocumentInfo, PageExtras, PageWriter};
use crate::params::take_integer;
use crate::{OutputError, Sink, ZipMethod, ZipWriter};

const EPUB_MIME: &[u8] = b"application/epub+zip";

/// Placeholder prefix for internal cross-chapter page links resolved at `finish()`.
const PAGE_LINK_PREFIX: &str = "\u{E000}PAGE:";
const PAGE_LINK_SUFFIX: &str = "\u{E001}";

struct Chapter {
    number: usize,
    title: String,
    body: String,
    has_content: bool,
}

impl Chapter {
    fn filename(&self) -> String {
        format!("chapter-{:04}.xhtml", self.number)
    }

    fn zip_path(&self) -> String {
        format!("EPUB/chapters/{}", self.filename())
    }
}

struct TocEntry {
    level: u8,
    title: String,
    href: String,
}

struct EpubWriter {
    chapter_level: u8,
    extra_css: String,
    stext: StextOptions,
    context: Context,
    info: DocumentInfo,
    zip: ZipWriter<Box<dyn Write + Send>>,
    images: ImageStore,
    chapters: Vec<Chapter>,
    toc: Vec<TocEntry>,
    /// Maps 1-based page number -> chapter filename (`chapter-0001.xhtml`).
    page_chapters: HashMap<usize, String>,
    page_count: usize,
    next_heading_id: usize,
    total_text_bytes: usize,
}

pub(super) fn writer(
    options: &mut Options,
    context: Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    let chapter_level = take_integer(
        options,
        "chapter-level",
        1..=6,
        "a heading level from 1 to 6",
    )?
    .unwrap_or(1) as u8;
    let extra_css = options.take_string("stylesheet").unwrap_or_default();
    let stext = take_semantic_stext(options, false)?;
    let mut zip = ZipWriter::new(sink.into_single()?);
    // EPUB 3.3 OCF requires `mimetype` first, stored uncompressed with no extra field.
    zip.add("mimetype", EPUB_MIME, ZipMethod::Stored)?;
    Ok(Box::new(EpubWriter {
        chapter_level,
        extra_css,
        stext,
        context,
        info: DocumentInfo::default(),
        zip,
        images: ImageStore::new("EPUB/images"),
        chapters: vec![Chapter {
            number: 1,
            title: "Chapter 1".to_owned(),
            body: String::new(),
            has_content: false,
        }],
        toc: Vec::new(),
        page_chapters: HashMap::new(),
        page_count: 0,
        next_heading_id: 0,
        total_text_bytes: 0,
    }))
}

impl EpubWriter {
    fn current_chapter_mut(&mut self) -> &mut Chapter {
        if self.chapters.is_empty() {
            self.chapters.push(Chapter {
                number: 1,
                title: "Chapter 1".to_owned(),
                body: String::new(),
                has_content: false,
            });
        }
        self.chapters.last_mut().expect("chapters is non-empty")
    }

    fn start_chapter(&mut self, title: String) {
        let number = self.chapters.len() + 1;
        self.chapters.push(Chapter {
            number,
            title,
            body: String::new(),
            has_content: false,
        });
    }

    fn push_html(&mut self, fragment: &str) -> Result<(), OutputError> {
        self.total_text_bytes = self.total_text_bytes.saturating_add(fragment.len());
        if self.total_text_bytes > self.context.limits.max_decoded_stream {
            return Err(OutputError::LimitExceeded("EPUB text in memory"));
        }
        let chapter = self.current_chapter_mut();
        chapter.body.push_str(fragment);
        chapter.has_content = true;
        Ok(())
    }

    fn write_blocks(
        &mut self,
        page: &TextPage,
        blocks: &[Block],
        links: &[Link],
    ) -> Result<(), OutputError> {
        let mut open_list: Option<&'static str> = None;
        for block in blocks {
            let list_item = match &block.content {
                BlockContent::Text(text) if text.role == TextRole::ListItem => Some(text),
                BlockContent::Vector(_) => continue,
                _ => None,
            };
            let marker = list_item.and_then(|text| {
                let chars = running_chars(page, page.block_lines(text));
                detect_list_marker(&chars)
            });
            let needed = list_item.map(|_| match marker {
                Some((ListMarker::Number(_), _)) => "ol",
                _ => "ul",
            });
            if open_list != needed {
                if let Some(tag) = open_list {
                    self.push_html(&format!("</{tag}>\n"))?;
                }
                if let Some(tag) = needed {
                    self.push_html(&format!("<{tag}>\n"))?;
                }
                open_list = needed;
            }

            match (&block.content, list_item) {
                (_, Some(item)) => {
                    let chars = running_chars(page, page.block_lines(item));
                    let (attrs, skip) = match marker {
                        Some((ListMarker::Number(n), len)) => (format!(" value=\"{n}\""), len),
                        Some((ListMarker::Bullet, len)) => (String::new(), len),
                        Some((ListMarker::Letter, _)) => {
                            (" style=\"list-style-type:none\"".to_owned(), 0)
                        }
                        None => (String::new(), 0),
                    };
                    let slice = chars.get(skip..).unwrap_or_default();
                    let dir = if is_rtl_chars(slice) {
                        " dir=\"rtl\""
                    } else {
                        ""
                    };
                    let runs = build_runs(page, slice, links, self.context.page_map());
                    let html = format!("<li{attrs}{dir}>{}</li>\n", format_runs(&runs, true));
                    self.push_html(&html)?;
                }
                (BlockContent::Text(text), None) => self.write_text_block(page, text, links)?,
                (BlockContent::Image(image), None) => self.write_image_block(image)?,
                (BlockContent::Grid(table), None) => self.write_table_block(page, table, links)?,
                (BlockContent::Structure(structure), None) => {
                    self.write_blocks(page, &structure.children, links)?;
                }
                _ => {}
            }
        }
        if let Some(tag) = open_list {
            self.push_html(&format!("</{tag}>\n"))?;
        }
        Ok(())
    }

    fn write_text_block(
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
            let mut text = String::new();
            for (idx, line) in lines.iter().enumerate() {
                if idx > 0 {
                    text.push('\n');
                }
                text.push_str(&page.line_text(line));
            }
            let html = format!("<pre><code>{}</code></pre>\n", escape_text(&text));
            return self.push_html(&html);
        }

        let chars = running_chars(page, lines);
        let dir = if is_rtl_chars(&chars) {
            " dir=\"rtl\""
        } else {
            ""
        };
        let runs = build_runs(page, &chars, links, self.context.page_map());
        match block.role {
            TextRole::Heading(level) => {
                let level = level.clamp(1, 6);
                let plain: String = chars.iter().map(|c| c.c).collect();
                let title = plain.trim().to_owned();
                if level <= self.chapter_level {
                    let current = self.current_chapter_mut();
                    if current.has_content {
                        self.start_chapter(if title.is_empty() {
                            format!("Chapter {}", self.chapters.len() + 1)
                        } else {
                            title.clone()
                        });
                    } else if !title.is_empty() {
                        current.title.clone_from(&title);
                    }
                }
                self.next_heading_id += 1;
                let hid = format!("h{}", self.next_heading_id);
                let chapter_file = self.current_chapter_mut().filename();
                if !title.is_empty() {
                    self.toc.push(TocEntry {
                        level,
                        title,
                        href: format!("chapters/{chapter_file}#{hid}"),
                    });
                }
                let html = format!(
                    "<h{level} id=\"{hid}\"{dir}>{}</h{level}>\n",
                    format_runs(&runs, false),
                );
                self.push_html(&html)
            }
            TextRole::Body => {
                let html = format!("<p{dir}>{}</p>\n", format_runs(&runs, true));
                self.push_html(&html)
            }
            role => {
                let html = format!(
                    "<p class=\"{}\"{dir}>{}</p>\n",
                    role.name(),
                    format_runs(&runs, true),
                );
                self.push_html(&html)
            }
        }
    }

    fn write_image_block(&mut self, block: &ImageBlock) -> Result<(), OutputError> {
        let stored = self.images.add_block(block, &self.context, &mut self.zip)?;
        let alt = escape_attribute(block.alternate.as_deref().unwrap_or(""));
        let html = format!(
            "<figure><img src=\"../images/{}\" alt=\"{alt}\"/></figure>\n",
            escape_attribute(&stored.filename),
        );
        self.push_html(&html)
    }

    fn write_table_block(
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
        let mut by_row: Vec<Vec<usize>> = vec![Vec::new(); rows];
        for (idx, cell) in table.cells.iter().enumerate() {
            if let Some(bucket) = by_row.get_mut(cell.row as usize) {
                bucket.push(idx);
            }
        }
        let header_rows = (table.header_rows as usize).min(rows);
        let mut html = String::from("<table>\n");
        for (r, indices) in by_row.iter_mut().enumerate() {
            indices.sort_by_key(|&idx| table.cells[idx].column);
            if r == 0 && header_rows > 0 {
                html.push_str("<thead>\n");
            } else if r == header_rows {
                html.push_str("<tbody>\n");
            }
            let tag = if r < header_rows { "th" } else { "td" };
            html.push_str("<tr>");
            for &idx in indices.iter() {
                let cell = &table.cells[idx];
                let _ = write!(html, "<{tag}");
                if cell.row_span > 1 {
                    let _ = write!(html, " rowspan=\"{}\"", cell.row_span);
                }
                if cell.column_span > 1 {
                    let _ = write!(html, " colspan=\"{}\"", cell.column_span);
                }
                html.push('>');
                let mut wrote = false;
                for block in &cell.blocks {
                    if let BlockContent::Text(tb) = &block.content {
                        if wrote {
                            html.push_str("<br/>");
                        }
                        let chars = running_chars(page, page.block_lines(tb));
                        let runs = build_runs(page, &chars, links, self.context.page_map());
                        html.push_str(&format_runs(&runs, true));
                        wrote = true;
                    }
                }
                let _ = write!(html, "</{tag}>");
            }
            html.push_str("</tr>\n");
            if header_rows > 0 && r + 1 == header_rows {
                html.push_str("</thead>\n");
            }
        }
        if rows > header_rows {
            html.push_str("</tbody>\n");
        }
        html.push_str("</table>\n");
        self.push_html(&html)
    }

    fn resolve_page_links(&self, body: &str) -> String {
        if !body.contains(PAGE_LINK_PREFIX) {
            return body.to_owned();
        }
        let mut out = String::with_capacity(body.len());
        let mut rest = body;
        while let Some((before, after)) = rest.split_once(PAGE_LINK_PREFIX) {
            out.push_str(before);
            if let Some((num_str, tail)) = after.split_once(PAGE_LINK_SUFFIX) {
                if let Ok(page_num) = num_str.parse::<usize>()
                    && let Some(chapter_file) = self.page_chapters.get(&page_num)
                {
                    let _ = write!(out, "{chapter_file}#page_{page_num}");
                } else {
                    let _ = write!(out, "#page_{num_str}");
                }
                rest = tail;
            } else {
                out.push_str(after);
                break;
            }
        }
        out.push_str(rest);
        out
    }
}

impl PageWriter for EpubWriter {
    fn set_info(&mut self, info: &DocumentInfo) {
        self.info = info.clone();
    }

    fn page(&mut self, page: &DisplayList, extras: &PageExtras) -> Result<(), OutputError> {
        let extracted = extract_page(page, &self.stext, &self.context)?;
        self.page_count += 1;
        let page_num = self.page_count;
        // If the page starts with a chapter-splitting heading, switch chapters before the page break marker.
        if let Some(first_heading) = leading_chapter_heading(&extracted, self.chapter_level)
            && self.current_chapter_mut().has_content
        {
            let title = if first_heading.is_empty() {
                format!("Chapter {}", self.chapters.len() + 1)
            } else {
                first_heading
            };
            self.start_chapter(title);
        }
        let chapter_file = self.current_chapter_mut().filename();
        self.page_chapters.insert(page_num, chapter_file);
        let anchor = format!(
            "<span id=\"page_{page_num}\" epub:type=\"pagebreak\" role=\"doc-pagebreak\" \
             aria-label=\"{page_num}\"/>\n"
        );
        self.current_chapter_mut().body.push_str(&anchor);
        self.write_blocks(&extracted, extracted.blocks(), &extras.links)?;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), OutputError> {
        let lang = doc_language(&self.info).to_owned();
        let book_title = doc_title(&self.info, "Untitled").to_owned();
        let uid = deterministic_identifier(&book_title, &self.chapters);

        // Ensure at least one chapter has a TOC entry.
        if self.toc.is_empty() {
            for chapter in &self.chapters {
                self.toc.push(TocEntry {
                    level: 1,
                    title: chapter.title.clone(),
                    href: format!("chapters/{}", chapter.filename()),
                });
            }
        }

        self.zip.add(
            "META-INF/container.xml",
            CONTAINER_XML.as_bytes(),
            ZipMethod::Deflate,
        )?;
        let css = if self.extra_css.is_empty() {
            DEFAULT_CSS.to_owned()
        } else {
            format!("{DEFAULT_CSS}\n{}\n", self.extra_css)
        };
        self.zip
            .add("EPUB/styles/book.css", css.as_bytes(), ZipMethod::Deflate)?;

        for chapter in &self.chapters {
            let resolved = self.resolve_page_links(&chapter.body);
            let xhtml = chapter_xhtml(&chapter.title, &lang, &resolved);
            self.zip
                .add(&chapter.zip_path(), xhtml.as_bytes(), ZipMethod::Deflate)?;
        }

        let nav = nav_xhtml(
            &book_title,
            &lang,
            &self.toc,
            self.page_count,
            &self.page_chapters,
        );
        self.zip
            .add("EPUB/nav.xhtml", nav.as_bytes(), ZipMethod::Deflate)?;
        let ncx = toc_ncx(&uid, &book_title, &self.toc);
        self.zip
            .add("EPUB/toc.ncx", ncx.as_bytes(), ZipMethod::Deflate)?;
        let opf = package_opf(
            &uid,
            &self.info,
            &book_title,
            &lang,
            &self.chapters,
            self.images.entries(),
        );
        self.zip
            .add("EPUB/package.opf", opf.as_bytes(), ZipMethod::Deflate)?;
        self.zip.finish()?;
        Ok(())
    }
}

fn leading_chapter_heading(page: &TextPage, chapter_level: u8) -> Option<String> {
    for block in page.blocks() {
        match &block.content {
            BlockContent::Text(tb) => {
                if let TextRole::Heading(level) = tb.role
                    && level.clamp(1, 6) <= chapter_level
                {
                    let chars = running_chars(page, page.block_lines(tb));
                    let text: String = chars.iter().map(|c| c.c).collect();
                    return Some(text.trim().to_owned());
                }
                return None;
            }
            BlockContent::Vector(_) => continue,
            _ => return None,
        }
    }
    None
}

fn format_runs(runs: &[Run], emit_bold: bool) -> String {
    let mut out = String::new();
    let mut index = 0;
    while let Some(first) = runs.get(index) {
        let link = first.link.clone();
        let mut end = index + 1;
        while runs.get(end).is_some_and(|r| r.link == link) {
            end += 1;
        }
        let group = &runs[index..end];
        let href = match &link {
            Some(ResolvedLink::External(uri)) => Some(escape_attribute(uri)),
            Some(ResolvedLink::InternalPage(p)) => {
                Some(format!("{PAGE_LINK_PREFIX}{p}{PAGE_LINK_SUFFIX}"))
            }
            None => None,
        };
        if let Some(href) = &href {
            let _ = write!(out, "<a href=\"{href}\">");
        }
        for run in group {
            write_styled_run(&mut out, run, emit_bold);
        }
        if href.is_some() {
            out.push_str("</a>");
        }
        index = end;
    }
    out
}

fn write_styled_run(out: &mut String, run: &Run, emit_bold: bool) {
    let mut tags: Vec<&'static str> = Vec::new();
    if emit_bold && run.style.contains(Style::BOLD) {
        tags.push("strong");
    }
    if run.style.contains(Style::ITALIC) {
        tags.push("em");
    }
    if run.style.contains(Style::UNDERLINE) {
        tags.push("u");
    }
    if run.style.contains(Style::STRIKEOUT) {
        tags.push("s");
    }
    if run.style.contains(Style::HIGHLIGHT) {
        tags.push("mark");
    }
    if run.style.contains(Style::MONOSPACE) {
        tags.push("code");
    }
    if run.style.contains(Style::SUPERSCRIPT) {
        tags.push("sup");
    } else if run.style.contains(Style::SUBSCRIPT) {
        tags.push("sub");
    }

    let mut css = String::new();
    if run.color != ColorRgba8::BLACK {
        let _ = write!(css, "color:{};", hex_hash(run.color));
    }
    if (run.size_pt - 12.0).abs() > 2.5 && emit_bold {
        let _ = write!(css, "font-size:{}pt;", num(run.size_pt));
    }
    let has_span = !css.is_empty() || run.rtl;
    if has_span {
        out.push_str("<span");
        if run.rtl {
            out.push_str(" dir=\"rtl\"");
        }
        if !css.is_empty() {
            let _ = write!(out, " style=\"{css}\"");
        }
        out.push('>');
    }
    for &tag in &tags {
        let _ = write!(out, "<{tag}>");
    }
    out.push_str(&escape_text(&run.text));
    for &tag in tags.iter().rev() {
        let _ = write!(out, "</{tag}>");
    }
    if has_span {
        out.push_str("</span>");
    }
}

fn chapter_xhtml(title: &str, lang: &str, body: &str) -> String {
    let lang = escape_attribute(lang);
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE html>\n\
         <html xmlns=\"http://www.w3.org/1999/xhtml\" \
         xmlns:epub=\"http://www.idpf.org/2007/ops\" xml:lang=\"{lang}\" lang=\"{lang}\">\n\
         <head>\n\
         <meta charset=\"utf-8\"/>\n\
         <title>{}</title>\n\
         <link rel=\"stylesheet\" type=\"text/css\" href=\"../styles/book.css\"/>\n\
         </head>\n\
         <body>\n{body}</body>\n</html>\n",
        escape_text(title),
    )
}

fn nav_xhtml(
    title: &str,
    lang: &str,
    toc: &[TocEntry],
    page_count: usize,
    page_chapters: &HashMap<usize, String>,
) -> String {
    let lang = escape_attribute(lang);
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE html>\n\
         <html xmlns=\"http://www.w3.org/1999/xhtml\" \
         xmlns:epub=\"http://www.idpf.org/2007/ops\" xml:lang=\"{lang}\" lang=\"{lang}\">\n\
         <head>\n\
         <meta charset=\"utf-8\"/>\n\
         <title>{}</title>\n\
         <link rel=\"stylesheet\" type=\"text/css\" href=\"styles/book.css\"/>\n\
         </head>\n\
         <body>\n\
         <nav epub:type=\"toc\" id=\"toc\">\n\
         <h1>Contents</h1>\n",
        escape_text(title),
    );
    write_nested_toc(&mut xml, toc);
    xml.push_str("</nav>\n");

    if page_count > 0 {
        xml.push_str("<nav epub:type=\"page-list\" id=\"page-list\">\n<h1>Pages</h1>\n<ol>\n");
        for page in 1..=page_count {
            if let Some(chapter_file) = page_chapters.get(&page) {
                let _ = writeln!(
                    xml,
                    "<li><a href=\"chapters/{chapter_file}#page_{page}\">{page}</a></li>"
                );
            }
        }
        xml.push_str("</ol>\n</nav>\n");
    }
    xml.push_str("</body>\n</html>\n");
    xml
}

/// Emits a valid nested `<ol>/<li>` TOC hierarchy with a single root `<ol>`.
fn write_nested_toc(xml: &mut String, toc: &[TocEntry]) {
    let Some(first) = toc.first() else {
        return;
    };
    xml.push_str("<ol>\n");
    let mut stack: Vec<u8> = vec![first.level];
    for (idx, entry) in toc.iter().enumerate() {
        if idx > 0 {
            while stack.len() > 1 && stack[stack.len() - 2] >= entry.level {
                xml.push_str("</li>\n</ol>\n");
                stack.pop();
            }
            if let Some(top) = stack.last_mut() {
                if entry.level <= *top {
                    *top = entry.level;
                    xml.push_str("</li>\n");
                } else {
                    xml.push_str("\n<ol>\n");
                    stack.push(entry.level);
                }
            }
        }
        let _ = write!(
            xml,
            "<li><a href=\"{}\">{}</a>",
            escape_attribute(&entry.href),
            escape_text(&entry.title),
        );
    }
    while stack.pop().is_some() {
        xml.push_str("</li>\n</ol>\n");
    }
}

fn toc_ncx(uid: &str, title: &str, toc: &[TocEntry]) -> String {
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <ncx xmlns=\"http://www.daisy.org/z3986/2005/ncx/\" version=\"2005-1\">\n\
         <head>\n\
         <meta name=\"dtb:uid\" content=\"{}\"/>\n\
         <meta name=\"dtb:depth\" content=\"1\"/>\n\
         <meta name=\"dtb:totalPageCount\" content=\"0\"/>\n\
         <meta name=\"dtb:maxPageNumber\" content=\"0\"/>\n\
         </head>\n\
         <docTitle><text>{}</text></docTitle>\n\
         <navMap>\n",
        escape_attribute(uid),
        escape_text(title),
    );
    for (idx, entry) in toc.iter().enumerate() {
        let play = idx + 1;
        let _ = writeln!(
            xml,
            "<navPoint id=\"navPoint-{play}\" playOrder=\"{play}\">\
             <navLabel><text>{}</text></navLabel>\
             <content src=\"{}\"/>\
             </navPoint>",
            escape_text(&entry.title),
            escape_attribute(&entry.href),
        );
    }
    xml.push_str("</navMap>\n</ncx>\n");
    xml
}

fn package_opf(
    uid: &str,
    info: &DocumentInfo,
    title: &str,
    lang: &str,
    chapters: &[Chapter],
    images: &[(String, String, &'static str)],
) -> String {
    let modified = escape_text(modified_timestamp(info));
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <package xmlns=\"http://www.idpf.org/2007/opf\" version=\"3.0\" unique-identifier=\"pub-id\">\n\
         <metadata xmlns:dc=\"http://purl.org/dc/elements/1.1/\">\n\
         <dc:identifier id=\"pub-id\">{}</dc:identifier>\n\
         <dc:title>{}</dc:title>\n\
         <dc:language>{}</dc:language>\n\
         <meta property=\"dcterms:modified\">{modified}</meta>\n",
        escape_text(uid),
        escape_text(title),
        escape_text(lang),
    );
    if let Some(author) = &info.author {
        let _ = writeln!(xml, "<dc:creator>{}</dc:creator>", escape_text(author));
    }
    if let Some(subject) = &info.subject {
        let _ = writeln!(
            xml,
            "<dc:description>{}</dc:description>",
            escape_text(subject)
        );
    }
    xml.push_str(
        "</metadata>\n<manifest>\n\
         <item id=\"nav\" href=\"nav.xhtml\" media-type=\"application/xhtml+xml\" properties=\"nav\"/>\n\
         <item id=\"ncx\" href=\"toc.ncx\" media-type=\"application/x-dtbncx+xml\"/>\n\
         <item id=\"css\" href=\"styles/book.css\" media-type=\"text/css\"/>\n",
    );
    for chapter in chapters {
        let _ = writeln!(
            xml,
            "<item id=\"ch{}\" href=\"chapters/{}\" media-type=\"application/xhtml+xml\"/>",
            chapter.number,
            chapter.filename(),
        );
    }
    for (idx, (filename, _, media_type)) in images.iter().enumerate() {
        let _ = writeln!(
            xml,
            "<item id=\"img{}\" href=\"images/{}\" media-type=\"{media_type}\"/>",
            idx + 1,
            escape_attribute(filename),
        );
    }
    xml.push_str("</manifest>\n<spine toc=\"ncx\">\n");
    for chapter in chapters {
        let _ = writeln!(xml, "<itemref idref=\"ch{}\"/>", chapter.number);
    }
    xml.push_str("</spine>\n</package>\n");
    xml
}

/// Derives a deterministic UUID-shaped identifier from document title and chapter titles.
fn deterministic_identifier(title: &str, chapters: &[Chapter]) -> String {
    let mut seed = title.as_bytes().to_vec();
    for chapter in chapters {
        seed.push(0);
        seed.extend_from_slice(chapter.title.as_bytes());
    }
    let h = sha256(&seed);
    format!(
        "urn:uuid:{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        h[0],
        h[1],
        h[2],
        h[3],
        h[4],
        h[5],
        (h[6] & 0x0f) | 0x50,
        h[7],
        (h[8] & 0x3f) | 0x80,
        h[9],
        h[10],
        h[11],
        h[12],
        h[13],
        h[14],
        h[15],
    )
}

const CONTAINER_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<container version=\"1.0\" xmlns=\"urn:oasis:names:tc:opendocument:xmlns:container\">\n\
  <rootfiles>\n\
    <rootfile full-path=\"EPUB/package.opf\" media-type=\"application/oebps-package+xml\"/>\n\
  </rootfiles>\n\
</container>\n";

const DEFAULT_CSS: &str = "body { font-family: serif; line-height: 1.5; margin: 1em; }\n\
h1, h2, h3, h4, h5, h6 { font-family: sans-serif; line-height: 1.25; page-break-after: avoid; }\n\
pre, code { font-family: monospace; }\n\
pre { white-space: pre-wrap; padding: 0.5em; background: #f6f6f6; }\n\
figure { margin: 1em 0; text-align: center; }\n\
img { max-width: 100%; height: auto; }\n\
table { border-collapse: collapse; margin: 1em 0; width: 100%; }\n\
th, td { border: 1px solid #ccc; padding: 0.35em 0.5em; text-align: left; }\n\
th { font-weight: bold; background: #f2f2f2; }\n\
.caption { font-style: italic; font-size: 0.9em; }\n\
.footnote { font-size: 0.85em; }\n";

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_core::archive;
    use rupdf_core::xml::Document;
    use rupdf_core::{Matrix, Point, Quad, Rect};
    use rupdf_display::{
        Destination, DisplayList, Event, Link, LinkTarget, Paint, Text, TextFont, TextSpan,
    };
    use rupdf_font::WritingMode;

    use super::*;
    use crate::picture::tests::two_pixels;
    use crate::webfont::tests::proportional;
    use crate::{OutputFormat, WriterOptions, create_writer};

    fn epub_page(heading: &str, body: &str, with_image: bool) -> DisplayList {
        let font = proportional(
            "BookSerif",
            1000.0,
            " ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789.",
        );
        let mut b = DisplayList::builder(Rect::new(0.0, 0.0, 400.0, 500.0));
        for &(content, y, size) in &[(heading, 40.0, 22.0), (body, 90.0, 12.0)] {
            let mut sp = TextSpan::new(
                TextFont::Font(font.clone()),
                Matrix::scale(size, -size),
                WritingMode::Horizontal,
            );
            let mut cursor = 20.0;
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
        if with_image {
            b.push(Event::FillImage {
                image: two_pixels(false, None),
                transform: Matrix::new(40.0, 0.0, 0.0, 20.0, 20.0, 140.0),
                alpha: 1.0,
                params: Default::default(),
            });
        }
        b.finish()
    }

    #[test]
    fn epub_splits_chapters_and_resolves_cross_chapter_links() {
        let p1 = epub_page("Chapter One", "See Chapter Two.", true);
        let p2 = epub_page("Chapter Two", "Final paragraph.", false);
        let extras1 = PageExtras {
            links: vec![Link {
                areas: vec![Quad::from_rect(Rect::new(15.0, 75.0, 250.0, 100.0))],
                target: LinkTarget::Internal(Destination::page_top(1)),
                description: None,
            }],
        };

        let make = || {
            let (sink, buffer) = Sink::memory();
            let mut writer =
                create_writer(OutputFormat::Epub, WriterOptions::default(), sink).expect("writer");
            let info = DocumentInfo {
                title: Some("My Book".to_owned()),
                author: Some("Author".to_owned()),
                ..DocumentInfo::default()
            };
            writer.set_info(&info);
            writer.add_page_with(&p1, &extras1).expect("p1");
            writer.add_page(&p2).expect("p2");
            writer.finish().expect("finish");
            buffer.take()
        };
        let bytes = make();
        assert_eq!(bytes, make(), "deterministic EPUB");
        assert_eq!(&bytes[30..38], b"mimetype");

        let zip = archive::open(bytes.into()).expect("ZIP");
        assert_eq!(zip.read("mimetype", 64).expect("mime"), EPUB_MIME);
        for name in zip.names() {
            if name.ends_with(".xml")
                || name.ends_with(".xhtml")
                || name.ends_with(".opf")
                || name.ends_with(".ncx")
            {
                let xml = zip.read(&name, 4 << 20).expect("entry");
                assert!(Document::parse(&xml).is_ok(), "invalid XML {name}");
            }
        }
        assert!(zip.contains("EPUB/chapters/chapter-0001.xhtml"));
        assert!(zip.contains("EPUB/chapters/chapter-0002.xhtml"));
        assert!(zip.contains("EPUB/images/image1.png"));
        let ch1 = String::from_utf8(
            zip.read("EPUB/chapters/chapter-0001.xhtml", 4 << 20)
                .expect("ch1"),
        )
        .expect("UTF-8");
        assert!(ch1.contains("href=\"chapter-0002.xhtml#page_2\""), "{ch1}");
        assert!(ch1.contains("src=\"../images/image1.png\""), "{ch1}");
        let nav =
            String::from_utf8(zip.read("EPUB/nav.xhtml", 4 << 20).expect("nav")).expect("UTF-8");
        assert!(
            nav.contains("Chapter One") && nav.contains("Chapter Two"),
            "{nav}"
        );
        assert!(nav.contains("epub:type=\"page-list\""), "{nav}");
    }

    #[test]
    fn epub_nested_toc_keeps_single_root_ol_and_remaps_page_subset_links() {
        let toc = vec![
            TocEntry {
                level: 2,
                title: "Preface".to_owned(),
                href: "chapters/chapter-0001.xhtml#h1".to_owned(),
            },
            TocEntry {
                level: 1,
                title: "Chapter One".to_owned(),
                href: "chapters/chapter-0001.xhtml#h2".to_owned(),
            },
            TocEntry {
                level: 3,
                title: "Deep Note".to_owned(),
                href: "chapters/chapter-0001.xhtml#h3".to_owned(),
            },
            TocEntry {
                level: 2,
                title: "Section 1.1".to_owned(),
                href: "chapters/chapter-0001.xhtml#h4".to_owned(),
            },
        ];
        let nav_xml = nav_xhtml("Test", "en", &toc, 0, &HashMap::new());
        let doc = Document::parse(nav_xml.as_bytes()).expect("valid nav.xhtml XML");
        let root = doc.root().expect("html root");
        let toc_nav = root
            .find_all("nav")
            .find(|n| n.attr("id") == Some("toc"))
            .expect("toc nav element");
        let direct_ols = toc_nav.elements().filter(|n| n.matches("ol")).count();
        assert_eq!(direct_ols, 1, "expected single root <ol> in {nav_xml}");
        for li in toc_nav.find_all("li") {
            let child_ols = li.elements().filter(|n| n.matches("ol")).count();
            assert!(
                child_ols <= 1,
                "each <li> may contain at most one child <ol>: {nav_xml}"
            );
        }

        let p5 = epub_page("Chapter Five", "JumpNext. JumpOut.", false);
        let p6 = epub_page("Chapter Six", "Destination page.", false);
        let extras5 = PageExtras {
            links: vec![
                Link {
                    areas: vec![Quad::from_rect(Rect::new(18.0, 75.0, 80.0, 100.0))],
                    target: LinkTarget::Internal(Destination::page_top(5)),
                    description: None,
                },
                Link {
                    areas: vec![Quad::from_rect(Rect::new(90.0, 75.0, 180.0, 100.0))],
                    target: LinkTarget::Internal(Destination::page_top(1)),
                    description: None,
                },
            ],
        };
        let map = [usize::MAX, usize::MAX, usize::MAX, usize::MAX, 0, 1];
        let options = WriterOptions::default().with_page_map(Some(&map));
        let (sink, buffer) = Sink::memory();
        let mut writer = create_writer(OutputFormat::Epub, options, sink).expect("writer");
        writer.add_page_with(&p5, &extras5).expect("p5");
        writer.add_page(&p6).expect("p6");
        writer.finish().expect("finish");

        let zip = archive::open(buffer.take().into()).expect("ZIP");
        let ch1 = String::from_utf8(
            zip.read("EPUB/chapters/chapter-0001.xhtml", 4 << 20)
                .expect("ch1"),
        )
        .expect("UTF-8");
        assert!(
            ch1.contains("href=\"chapter-0002.xhtml#page_2\""),
            "remapped link to page 6 -> output page 2 missing: {ch1}"
        );
        assert!(
            !ch1.contains("page_1\"") || !ch1.contains(">JumpOut"),
            "excluded page link should be dropped: {ch1}"
        );
    }
}
