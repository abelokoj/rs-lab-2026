//! Blocks and lines as JSON.

use std::io::{self, Write};

use rupdf_core::Rect;
use rupdf_core::number::format_real_f32;

use super::{family, font_name, hex, string};
use crate::{Block, BlockContent, Line, Style, Table, TextPage};

/// Writes one JSON object. Coordinates and sizes are multiplied by `scale`.
pub(super) fn write(out: &mut dyn Write, page: &TextPage, scale: f32) -> io::Result<()> {
    write!(out, "{{\"blocks\":")?;
    write_blocks(out, page, page.blocks(), scale)?;
    writeln!(out, "}}")
}

fn write_blocks(
    out: &mut dyn Write,
    page: &TextPage,
    blocks: &[Block],
    scale: f32,
) -> io::Result<()> {
    write!(out, "[")?;
    for (index, block) in blocks.iter().enumerate() {
        if index > 0 {
            write!(out, ",")?;
        }
        let kind = match &block.content {
            BlockContent::Text(_) => "text",
            BlockContent::Image(_) => "image",
            BlockContent::Vector(_) => "vector",
            BlockContent::Structure(_) => "structure",
            BlockContent::Grid(_) => "grid",
        };
        write!(
            out,
            "{{\"type\":\"{kind}\",\"bbox\":{}",
            area(block.bbox, scale)
        )?;
        match &block.content {
            BlockContent::Text(text) => {
                write!(out, ",\"role\":\"{}\",\"lines\":[", text.role.name())?;
                for (index, line) in page.block_lines(text).iter().enumerate() {
                    if index > 0 {
                        write!(out, ",")?;
                    }
                    write_line(out, page, line, scale)?;
                }
                write!(out, "]")?;
            }
            BlockContent::Image(block) => {
                if let Some(text) = &block.alternate {
                    write!(out, ",\"alt\":{}", quoted(text)?)?;
                }
            }
            BlockContent::Vector(vector) => write!(
                out,
                ",\"stroked\":{},\"rectangle\":{},\"color\":\"{}\"",
                vector.is_stroked,
                vector.is_rectangle,
                hex(vector.color)
            )?,
            BlockContent::Structure(structure) => {
                write!(
                    out,
                    ",\"index\":{},\"raw\":{},\"std\":\"{}\",\"blocks\":",
                    structure.index,
                    quoted(&structure.name)?,
                    structure.role.map_or("", |role| role.name())
                )?;
                write_blocks(out, page, &structure.children, scale)?;
            }
            BlockContent::Grid(table) => write_table(out, page, table, scale)?,
        }
        write!(out, "}}")?;
    }
    write!(out, "]")
}

fn write_table(out: &mut dyn Write, page: &TextPage, table: &Table, scale: f32) -> io::Result<()> {
    write!(
        out,
        ",\"rows\":{},\"columns\":{},\"header_rows\":{},\"cells\":[",
        table.rows(),
        table.columns(),
        table.header_rows
    )?;
    for (index, cell) in table.cells.iter().enumerate() {
        if index > 0 {
            write!(out, ",")?;
        }
        write!(
            out,
            "{{\"row\":{},\"column\":{},\"row_span\":{},\"column_span\":{},\"bbox\":{},\"blocks\":",
            cell.row,
            cell.column,
            cell.row_span,
            cell.column_span,
            area(cell.bbox, scale)
        )?;
        write_blocks(out, page, &cell.blocks, scale)?;
        write!(out, "}}")?;
    }
    write!(out, "]")
}

/// Writes a line with the font of its first character. The option `preserve_spans` makes every
/// change of font start a new line.
fn write_line(out: &mut dyn Write, page: &TextPage, line: &Line, scale: f32) -> io::Result<()> {
    write!(
        out,
        "{{\"wmode\":{},\"bbox\":{}",
        u8::from(line.is_vertical()),
        area(line.bbox, scale)
    )?;
    let chars = page.line_chars(line);
    if let Some(first) = chars.first() {
        let font = page.font(first.font);
        let choose = |style, yes, no| {
            if first.style.contains(style) { yes } else { no }
        };
        write!(
            out,
            ",\"font\":{{\"name\":{},\"family\":\"{}\",\"weight\":\"{}\",\"style\":\"{}\",\
             \"size\":{}}},\"x\":{},\"y\":{}",
            quoted(font_name(font))?,
            family(font),
            choose(Style::BOLD, "bold", "normal"),
            choose(Style::ITALIC, "italic", "normal"),
            format_real_f32(first.size * scale),
            format_real_f32(first.origin.x * scale),
            format_real_f32(first.origin.y * scale)
        )?;
    }
    write!(out, ",\"text\":{}}}", quoted(&string(chars))?)
}

fn area(area: Rect, scale: f32) -> String {
    format!(
        "{{\"x\":{},\"y\":{},\"w\":{},\"h\":{}}}",
        format_real_f32(area.x0 * scale),
        format_real_f32(area.y0 * scale),
        format_real_f32(area.width() * scale),
        format_real_f32(area.height() * scale)
    )
}

fn quoted(text: &str) -> io::Result<String> {
    Ok(serde_json::to_string(text)?)
}
