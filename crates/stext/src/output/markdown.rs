//! Markdown, with tables as in GitHub Flavored Markdown.

use std::io::{self, Write};

use super::xhtml::marker_of;
use super::{ImageOutput, OutputOptions, image, string, text};
use crate::letters::ListMarker;
use crate::{Block, BlockContent, Style, Table, TextBlock, TextChar, TextPage, TextRole};

/// Properties with their marks, from the outermost to the innermost.
static MARKS: [(Style, &str, &str); 7] = [
    (Style::HIGHLIGHT, "<mark>", "</mark>"),
    (Style::UNDERLINE, "<u>", "</u>"),
    (Style::SUPERSCRIPT, "<sup>", "</sup>"),
    (Style::SUBSCRIPT, "<sub>", "</sub>"),
    (Style::STRIKEOUT, "~~", "~~"),
    (Style::BOLD, "**", "**"),
    (Style::ITALIC, "*", "*"),
];

pub(super) fn write(
    out: &mut dyn Write,
    page: &TextPage,
    options: &OutputOptions,
) -> io::Result<()> {
    let mut parts = Vec::new();
    collect(page, page.blocks(), options, &mut parts);
    let mut was_item = false;
    for (index, part) in parts.iter().enumerate() {
        // The items of a list follow each other without empty lines.
        if index > 0 && !(was_item && part.is_item) {
            writeln!(out)?;
        }
        writeln!(out, "{}", part.text)?;
        was_item = part.is_item;
    }
    Ok(())
}

struct Part {
    text: String,
    is_item: bool,
}

fn collect(page: &TextPage, blocks: &[Block], options: &OutputOptions, parts: &mut Vec<Part>) {
    for block in blocks {
        let (text, is_item) = match &block.content {
            BlockContent::Text(text) => (paragraph(page, text), text.role == TextRole::ListItem),
            BlockContent::Structure(structure) => {
                collect(page, &structure.children, options, parts);
                continue;
            }
            BlockContent::Grid(table) => (table_text(page, table), false),
            BlockContent::Image(block) => {
                let description = escaped(block.alternate.as_deref().unwrap_or(""));
                let address = match options.images {
                    ImageOutput::Embed => image::data_uri(
                        &block.image,
                        page.stencil_color(block),
                        options.image_limit,
                    ),
                    ImageOutput::Describe => None,
                };
                let text = address.map_or_else(
                    || description.clone(),
                    |address| format!("![{description}]({address})"),
                );
                (text, false)
            }
            BlockContent::Vector(_) => continue,
        };
        if !text.is_empty() {
            parts.push(Part { text, is_item });
        }
    }
}

fn paragraph(page: &TextPage, block: &TextBlock) -> String {
    let lines = page.block_lines(block);
    let chars = page.running_text(lines);
    match block.role {
        TextRole::Heading(level) => {
            let marks = "#".repeat(usize::from(level.clamp(1, 6)));
            format!("{marks} {}", inline(&chars, Style::BOLD))
        }
        TextRole::Code => {
            let text = text::lines(page, lines);
            let fence = "`".repeat(longest_run(&text, '`').max(2) + 1);
            format!("{fence}\n{text}{fence}")
        }
        TextRole::ListItem => match marker_of(page, block) {
            Some((marker, length)) => {
                let rest = chars.get(length..).unwrap_or_default();
                match marker {
                    ListMarker::Bullet => format!("- {}", inline(rest, Style::default())),
                    ListMarker::Number(number) => {
                        format!("{number}. {}", inline(rest, Style::default()))
                    }
                    ListMarker::Letter => format!("- {}", inline(&chars, Style::default())),
                }
            }
            None => format!("- {}", inline(&chars, Style::default())),
        },
        _ => guarded(inline(&chars, Style::default())),
    }
}

/// Keeps the start of a paragraph from turning it into a heading, list, or quotation.
fn guarded(text: String) -> String {
    if text.starts_with(['#', '+', '-', '=']) {
        return format!("\\{text}");
    }
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    match text.split_at_checked(digits) {
        Some((number, rest)) if digits > 0 && rest.starts_with(['.', ')']) => {
            format!("{number}\\{rest}")
        }
        _ => text,
    }
}

fn table_text(page: &TextPage, table: &Table) -> String {
    let mut text = String::new();
    for (index, row) in page.table_rows(table).iter().enumerate() {
        let cells: Vec<String> = page
            .row_text(row)
            .iter()
            .map(|text| escaped(text))
            .collect();
        text.push_str(&format!("| {} |\n", cells.join(" | ")));
        // The format needs a header, so the first row serves as one.
        if index == 0 {
            text.push_str(&format!("|{}\n", " --- |".repeat(cells.len())));
        }
    }
    text.truncate(text.trim_end().len());
    text
}

/// Returns characters with marks for their formatting, except for the ignored properties.
fn inline(chars: &[TextChar], ignored: Style) -> String {
    let look = |ch: &TextChar| ch.style.intersection(Style::FORMATTING).without(ignored);
    let mut markdown = String::new();
    for run in chars.chunk_by(|a, b| look(a) == look(b)) {
        let style = run.first().map(look).unwrap_or_default();
        let whole = string(run);
        let text = whole.trim();
        if text.is_empty() {
            markdown.push_str(&whole);
            continue;
        }
        // Marks only work directly beside the text, so spaces stay outside.
        let start = whole.len() - whole.trim_start().len();
        let (before, rest) = whole.split_at(start);
        let after = &rest[text.len()..];
        let marks = || {
            MARKS
                .iter()
                .filter(|(property, ..)| style.contains(*property))
        };
        markdown.push_str(before);
        markdown.extend(marks().map(|(_, open, _)| *open));
        if style.contains(Style::MONOSPACE) {
            markdown.push_str(&code(text));
        } else {
            markdown.push_str(&escaped(text));
        }
        markdown.extend(marks().rev().map(|(.., close)| *close));
        markdown.push_str(after);
    }
    markdown
}

fn code(text: &str) -> String {
    let longest = longest_run(text, '`');
    if longest == 0 {
        return format!("`{text}`");
    }
    let fence = "`".repeat(longest + 1);
    format!("{fence} {text} {fence}")
}

fn longest_run(text: &str, wanted: char) -> usize {
    text.split(|c| c != wanted).map(str::len).max().unwrap_or(0)
}

/// Puts a backslash before every character that would mean something else.
fn escaped(text: &str) -> String {
    let mut markdown = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let is_special = matches!(
            c,
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '|' | '~'
        ) || (c == '&'
            && chars
                .peek()
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '#'));
        if is_special {
            markdown.push('\\');
        }
        markdown.push(c);
    }
    markdown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_characters_are_escaped() {
        assert_eq!(escaped("a*b_c & d&lt;"), "a\\*b\\_c & d\\&lt;");
        assert_eq!(guarded("# x".to_owned()), "\\# x");
        assert_eq!(guarded("2026. x".to_owned()), "2026\\. x");
        assert_eq!(guarded("2026 x".to_owned()), "2026 x");
        assert_eq!(code("a`b"), "`` a`b ``");
    }
}
