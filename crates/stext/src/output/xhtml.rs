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

fn write_blocks(
    out: &mut dyn Write,
    page: &TextPage,
    blocks: &[Block],
    options: &OutputOptions,
) -> io::Result<()> {
    // The list that is still open.
    let mut list: Option<&str> = None;
    for block in blocks {
        let item = match &block.content {
            BlockContent::Text(text) if text.role == TextRole::ListItem => Some(text),
            // Vectors are not written, so they do not end a list either.
            BlockContent::Vector(_) => continue,
            _ => None,
        };
        let marker = item.and_then(|text| marker_of(page, text));
        let needed = item.map(|_| match marker {
            Some((ListMarker::Number(_), _)) => "ol",
            _ => "ul",
        });
        if list != needed {
            if let Some(name) = list {
                writeln!(out, "</{name}>")?;
            }
            if let Some(name) = needed {
                writeln!(out, "<{name}>")?;
            }
            list = needed;
        }
        match (&block.content, item) {
            (_, Some(item)) => write_item(out, page, item, marker)?,
            (BlockContent::Text(text), None) => write_text(out, page, text)?,
            (BlockContent::Image(block), None) => write_image(out, page, block, options)?,
            (BlockContent::Grid(table), None) => write_table(out, page, table)?,
            (BlockContent::Structure(structure), None) => {
                let name = match structure.role {
                    Some(StructureRole::Art) => Some("article"),
                    Some(StructureRole::Sect) => Some("section"),
                    Some(StructureRole::Aside) => Some("aside"),
                    Some(StructureRole::BlockQuote) => Some("blockquote"),
                    Some(StructureRole::Div | StructureRole::FeNote | StructureRole::Artifact) => {
                        Some("div")
                    }
                    _ => None,
                };
                if let Some(name) = name {
                    writeln!(out, "<{name}>")?;
                }
                write_blocks(out, page, &structure.children, options)?;
                if let Some(name) = name {
                    writeln!(out, "</{name}>")?;
                }
            }
            (BlockContent::Vector(_), None) => {}
        }
    }
    if let Some(name) = list {
        writeln!(out, "</{name}>")?;
    }
    Ok(())
}

/// Finds the marker at the start of a list item.
pub(super) fn marker_of(page: &TextPage, text: &TextBlock) -> Option<(ListMarker, usize)> {
    let first = page.block_lines(text).first()?;
    list_marker(page.line_chars(first).iter().map(|ch| ch.c))
}

fn write_item(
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
    writeln!(
        out,
        "<li{attributes}>{}</li>",
        inline(text, Style::default())
    )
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
