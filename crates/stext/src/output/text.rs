//! Plain text.

use std::io::{self, Write};

use crate::flat::Joint;
use crate::{Block, BlockContent, Line, TextPage};

pub(super) fn write(out: &mut dyn Write, page: &TextPage, blocks: &[Block]) -> io::Result<()> {
    for block in blocks {
        match &block.content {
            BlockContent::Text(text) => {
                writeln!(out, "{}", lines(page, page.block_lines(text)))?;
            }
            BlockContent::Structure(structure) => write(out, page, &structure.children)?,
            BlockContent::Grid(table) => {
                for row in page.table_rows(table) {
                    writeln!(out, "{}", page.row_text(&row).join("\t"))?;
                }
                writeln!(out)?;
            }
            BlockContent::Image(_) | BlockContent::Vector(_) => {}
        }
    }
    Ok(())
}

/// Returns the text of some lines, each ending in a line break.
///
/// The rest of a broken word moves up to the line where the word starts.
pub(super) fn lines(page: &TextPage, lines: &[Line]) -> String {
    let mut text = String::new();
    // A broken word is being finished; the line break comes after it.
    let mut owes_break = false;
    for (index, line) in lines.iter().enumerate() {
        for ch in page.line_chars(line) {
            if owes_break && ch.c.is_whitespace() {
                text.push('\n');
                owes_break = false;
            } else {
                text.push(ch.c);
            }
        }
        let next = lines.get(index + 1);
        if next.is_some_and(|next| page.joint(line, next) == Joint::Hyphen) {
            text.pop();
            owes_break = true;
        } else if !next.is_some_and(|next| next.is_joined) {
            text.push('\n');
            owes_break = false;
        }
    }
    text
}
