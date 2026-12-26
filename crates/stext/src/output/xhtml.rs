//! XHTML with the meaning of the text, but not its place.

use std::io::{self, Write};
use std::ops::Range;

use rupdf_core::xml::{escape_attribute, escape_text};
use rupdf_display::StructureRole;

use super::{ImageOutput, OutputOptions, image, string, text};
use crate::letters::{ListMarker, list_marker};
use crate::{
    Block, BlockContent, ImageBlock, Line, Style, Table, TextBlock, TextChar, TextPage, TextRole,
};

/// Properties with the elements that show them, from the outermost to the innermost.
static ELEMENTS: [(Style, &str); 8] = [
    (Style::BOLD, "b"),
    (Style::ITALIC, "i"),
    (Style::UNDERLINE, "u"),
    (Style::STRIKEOUT, "s"),
    (Style::HIGHLIGHT, "mark"),
    (Style::MONOSPACE, "code"),
    (Style::SUPERSCRIPT, "sup"),
    (Style::SUBSCRIPT, "sub"),
];

pub(super) fn write(
    out: &mut dyn Write,
    page: &TextPage,
    page_number: usize,
    options: &OutputOptions,
) -> io::Result<()> {
    writeln!(out, "<div id=\"page{page_number}\">")?;
    write_blocks(out, page, page.blocks(), options)?;
    writeln!(out, "</div>")
}

/// Writes the lines that a range of characters touches as paragraphs.
pub(super) fn write_selection(
    out: &mut dyn Write,
    page: &TextPage,
    chars: Range<u32>,
) -> io::Result<()> {
    let lines: Vec<Line> = page
        .parts(chars)
        .map(|(line, chars)| Line {
            chars,
            ..line.clone()
        })
        .collect();
    for paragraph in lines.chunk_by(|_, next| !next.starts_block) {
        let text = page.running_text(paragraph);
        writeln!(out, "<p>{}</p>", inline(&text, Style::default()))?;
    }
    Ok(())
}

/// Tracks nested list item depth from structure `<L>` ancestry and visual indentation.
#[derive(Default)]
pub(super) struct ListDepthTracker {
    indents: Vec<f32>,
}

impl ListDepthTracker {
    pub(super) fn reset(&mut self) {
        self.indents.clear();
    }

    pub(super) fn depth(
        &mut self,
        page: &TextPage,
        block: &TextBlock,
        extra_list_ancestors: usize,
    ) -> usize {
        let tag_depth = list_tag_depth(page, block).max(extra_list_ancestors);
        let Some(first_line) = page.block_lines(block).first() else {
            return tag_depth;
        };
        let is_rtl = page
            .line_chars(first_line)
            .first()
            .is_some_and(|ch| ch.bidi_level % 2 == 1);
        let edge = if is_rtl {
            -first_line.bbox.x1
        } else {
            first_line.bbox.x0
        };
        let step = 0.75 * first_line.size.max(8.0);
        while self
            .indents
            .last()
            .is_some_and(|&prev| edge < prev - step * 0.5)
        {
            self.indents.pop();
        }
        if self.indents.is_empty() {
            self.indents.push(edge);
        } else if let Some(&last) = self.indents.last()
            && edge > last + step
        {
            self.indents.push(edge);
        }
        let visual_depth = self.indents.len().saturating_sub(1);
        tag_depth.max(visual_depth)
    }
}

fn list_tag_depth(page: &TextPage, block: &TextBlock) -> usize {
    let mut current = page
        .block_lines(block)
        .iter()
        .flat_map(|line| page.line_chars(line))
        .find_map(|ch| ch.structure);
    let mut lists = 0_usize;
    while let Some(id) = current {
        let Some(element) = page.structure(id) else {
            break;
        };
        if element.role == Some(StructureRole::List) || element.name.as_ref() == "L" {
            lists += 1;
        }
        current = element.parent;
    }
    lists.saturating_sub(1)
}

fn close_open_lists(out: &mut dyn Write, open_lists: &mut Vec<&'static str>) -> io::Result<()> {
    while let Some(tag) = open_lists.pop() {
        writeln!(out, "</li>\n</{tag}>")?;
    }
    Ok(())
}

fn write_blocks(
    out: &mut dyn Write,
    page: &TextPage,
    blocks: &[Block],
    options: &OutputOptions,
) -> io::Result<()> {
    let mut open_lists: Vec<&'static str> = Vec::new();
    let mut list_tracker = ListDepthTracker::default();
    write_blocks_in_scope(
        out,
        page,
        blocks,
        options,
        0,
        &mut open_lists,
        &mut list_tracker,
    )?;
    close_open_lists(out, &mut open_lists)
}

fn write_blocks_in_scope(
    out: &mut dyn Write,
    page: &TextPage,
    blocks: &[Block],
    options: &OutputOptions,
    list_ancestors: usize,
    open_lists: &mut Vec<&'static str>,
    list_tracker: &mut ListDepthTracker,
) -> io::Result<()> {
    for block in blocks {
        match &block.content {
            BlockContent::Vector(_) => continue,
            BlockContent::Text(text) if text.role == TextRole::ListItem => {
                let marker = marker_of(page, text);
                let kind = match marker {
                    Some((ListMarker::Number(_), _)) => "ol",
                    _ => "ul",
                };
                let raw_depth = list_tracker.depth(page, text, list_ancestors.saturating_sub(1));
                let target_depth = raw_depth.min(open_lists.len());
                while open_lists.len() > target_depth + 1 {
                    if let Some(inner) = open_lists.pop() {
                        writeln!(out, "</li>\n</{inner}>")?;
                    }
                }
                if open_lists.len() == target_depth + 1 {
                    if open_lists[target_depth] == kind {
                        writeln!(out, "</li>")?;
                    } else {
                        let old = open_lists[target_depth];
                        writeln!(out, "</li>\n</{old}>\n<{kind}>")?;
                        open_lists[target_depth] = kind;
                    }
                } else {
                    if target_depth > 0 {
                        writeln!(out)?;
                    }
                    writeln!(out, "<{kind}>")?;
                    open_lists.push(kind);
                }
                write_open_item(out, page, text, marker)?;
            }
            BlockContent::Structure(structure) => {
                let wrapper = match structure.role {
                    Some(StructureRole::Art) => Some("article"),
                    Some(StructureRole::Sect) => Some("section"),
                    Some(StructureRole::Aside) => Some("aside"),
                    Some(StructureRole::BlockQuote) => Some("blockquote"),
                    Some(StructureRole::Div | StructureRole::FeNote | StructureRole::Artifact) => {
                        Some("div")
                    }
                    _ => None,
                };
                let is_list =
                    structure.role == Some(StructureRole::List) || structure.name.as_ref() == "L";
                if let Some(name) = wrapper {
                    close_open_lists(out, open_lists)?;
                    list_tracker.reset();
                    writeln!(out, "<{name}>")?;
                    let mut inner_lists = Vec::new();
                    let mut inner_tracker = ListDepthTracker::default();
                    write_blocks_in_scope(
                        out,
                        page,
                        &structure.children,
                        options,
                        0,
                        &mut inner_lists,
                        &mut inner_tracker,
                    )?;
                    close_open_lists(out, &mut inner_lists)?;
                    writeln!(out, "</{name}>")?;
                } else {
                    write_blocks_in_scope(
                        out,
                        page,
                        &structure.children,
                        options,
                        list_ancestors + usize::from(is_list),
                        open_lists,
                        list_tracker,
                    )?;
                }
            }
            BlockContent::Text(text) => {
                close_open_lists(out, open_lists)?;
                list_tracker.reset();
                write_text(out, page, text)?;
            }
            BlockContent::Image(block) => {
                close_open_lists(out, open_lists)?;
                list_tracker.reset();
                write_image(out, page, block, options)?;
            }
            BlockContent::Grid(table) => {
                close_open_lists(out, open_lists)?;
                list_tracker.reset();
                write_table(out, page, table)?;
            }
        }
    }
    Ok(())
}

/// Finds the marker at the start of a list item.
pub(super) fn marker_of(page: &TextPage, text: &TextBlock) -> Option<(ListMarker, usize)> {
    let first = page.block_lines(text).first()?;
    list_marker(page.line_chars(first).iter().map(|ch| ch.c))
}

fn write_open_item(
    out: &mut dyn Write,
    page: &TextPage,
    item: &TextBlock,
    marker: Option<(ListMarker, usize)>,
) -> io::Result<()> {
    let text = page.running_text(page.block_lines(item));
    let (attributes, skipped) = match marker {
        Some((ListMarker::Number(number), length)) => (format!(" value=\"{number}\""), length),
        Some((ListMarker::Bullet, length)) => (String::new(), length),
        // Letters and Roman numerals stay in the text, which keeps them as they are.
        Some((ListMarker::Letter, _)) => (" style=\"list-style-type:none\"".to_owned(), 0),
        None => (String::new(), 0),
    };
    let text = text.get(skipped..).unwrap_or_default();
    write!(out, "<li{attributes}>{}", inline(text, Style::default()))
}

fn write_text(out: &mut dyn Write, page: &TextPage, block: &TextBlock) -> io::Result<()> {
    let lines = page.block_lines(block);
    let text = page.running_text(lines);
    match block.role {
        TextRole::Heading(level) => {
            let level = level.clamp(1, 6);
            let text = inline(&text, Style::BOLD);
            writeln!(out, "<h{level}>{text}</h{level}>")
        }
        TextRole::Code => {
            let text = escape_text(text::lines(page, lines).trim_end_matches('\n'));
            writeln!(out, "<pre><code>{text}</code></pre>")
        }
        TextRole::Body => writeln!(out, "<p>{}</p>", inline(&text, Style::default())),
        role => {
            let text = inline(&text, Style::default());
            writeln!(out, "<p class=\"{}\">{text}</p>", role.name())
        }
    }
}

fn write_image(
    out: &mut dyn Write,
    page: &TextPage,
    block: &ImageBlock,
    options: &OutputOptions,
) -> io::Result<()> {
    let description = block.alternate.as_deref().unwrap_or("");
    let address = match options.images {
        ImageOutput::Embed => {
            image::data_uri(&block.image, page.stencil_color(block), options.image_limit)
        }
        ImageOutput::Describe => None,
    };
    match address {
        Some(address) => writeln!(
            out,
            "<p><img alt=\"{}\" src=\"{address}\"/></p>",
            escape_attribute(description)
        ),
        None if description.is_empty() => Ok(()),
        None => writeln!(out, "<p class=\"image\">{}</p>", escape_text(description)),
    }
}

fn write_table(out: &mut dyn Write, page: &TextPage, table: &Table) -> io::Result<()> {
    writeln!(out, "<table>")?;
    for (index, row) in page.table_rows(table).iter().enumerate() {
        let name = if index < table.header_rows as usize {
            "th"
        } else {
            "td"
        };
        write!(out, "<tr>")?;
        for cell in row.iter().flatten() {
            let mut text = String::new();
            for block in &cell.blocks {
                if let BlockContent::Text(block) = &block.content {
                    if !text.is_empty() {
                        text.push_str("<br/>");
                    }
                    let chars = page.running_text(page.block_lines(block));
                    text.push_str(&inline(&chars, Style::default()));
                }
            }
            write!(out, "<{name}")?;
            for (attribute, span) in [("rowspan", cell.row_span), ("colspan", cell.column_span)] {
                if span > 1 {
                    write!(out, " {attribute}=\"{span}\"")?;
                }
            }
            write!(out, ">{text}</{name}>")?;
        }
        writeln!(out, "</tr>")?;
    }
    writeln!(out, "</table>")
}

/// Returns characters with elements for their formatting, except for the ignored properties.
fn inline(chars: &[TextChar], ignored: Style) -> String {
    let look = |ch: &TextChar| ch.style.intersection(Style::FORMATTING).without(ignored);
    let mut html = String::new();
    for run in chars.chunk_by(|a, b| look(a) == look(b)) {
        let style = run.first().map(look).unwrap_or_default();
        let names = || {
            ELEMENTS
                .iter()
                .filter(|(property, _)| style.contains(*property))
                .map(|(_, name)| name)
        };
        for name in names() {
            html.push_str(&format!("<{name}>"));
        }
        html.push_str(&escape_text(&string(run)));
        for name in names().rev() {
            html.push_str(&format!("</{name}>"));
        }
    }
    html
}
