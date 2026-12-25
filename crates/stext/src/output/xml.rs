//! Every character with its place, as XML.

use std::io::{self, Write};

use rupdf_core::number::format_real_f32 as number;
use rupdf_core::xml::escape_attribute;
use rupdf_core::{Quad, Rect};

use super::{font_name, hex};
use crate::{Block, BlockContent, Line, TextPage};

pub(super) fn write(out: &mut dyn Write, page: &TextPage, page_number: usize) -> io::Result<()> {
    let bounds = page.bounds();
    writeln!(
        out,
        "<page id=\"page{page_number}\" width=\"{}\" height=\"{}\">",
        number(bounds.width()),
        number(bounds.height())
    )?;
    write_blocks(out, page, page.blocks())?;
    writeln!(out, "</page>")
}

fn write_blocks(out: &mut dyn Write, page: &TextPage, blocks: &[Block]) -> io::Result<()> {
    for block in blocks {
        let bbox = corners(block.bbox);
        match &block.content {
            BlockContent::Text(text) => {
                writeln!(out, "<block bbox=\"{bbox}\">")?;
                for line in page.block_lines(text) {
                    write_line(out, page, line)?;
                }
                writeln!(out, "</block>")?;
            }
            BlockContent::Image(block) => {
                write!(out, "<image bbox=\"{bbox}\"")?;
                if let Some(text) = &block.alternate {
                    write!(out, " alt=\"{}\"", escape_attribute(text))?;
                }
                writeln!(out, "/>")?;
            }
            BlockContent::Vector(vector) => {
                let operation = if vector.is_stroked { "stroke" } else { "fill" };
                writeln!(
                    out,
                    "<vector bbox=\"{bbox}\" type=\"{operation}\" color=\"{}\"/>",
                    hex(vector.color)
                )?;
            }
            BlockContent::Structure(structure) => {
                writeln!(
                    out,
                    "<struct index=\"{}\" raw=\"{}\" std=\"{}\" bbox=\"{bbox}\">",
                    structure.index,
                    escape_attribute(&structure.name),
                    structure.role.map_or("", |role| role.name())
                )?;
                write_blocks(out, page, &structure.children)?;
                writeln!(out, "</struct>")?;
            }
            BlockContent::Grid(table) => {
                writeln!(
                    out,
                    "<grid bbox=\"{bbox}\" xpos=\"{}\" ypos=\"{}\" header-rows=\"{}\">",
                    numbers(&table.column_edges),
                    numbers(&table.row_edges),
                    table.header_rows
                )?;
                for cell in &table.cells {
                    writeln!(
                        out,
                        "<cell row=\"{}\" column=\"{}\" rowspan=\"{}\" colspan=\"{}\" \
                         bbox=\"{}\">",
                        cell.row,
                        cell.column,
                        cell.row_span,
                        cell.column_span,
                        corners(cell.bbox)
                    )?;
                    write_blocks(out, page, &cell.blocks)?;
                    writeln!(out, "</cell>")?;
                }
                writeln!(out, "</grid>")?;
            }
        }
    }
    Ok(())
}

fn write_line(out: &mut dyn Write, page: &TextPage, line: &Line) -> io::Result<()> {
    writeln!(
        out,
        "<line bbox=\"{}\" wmode=\"{}\" dir=\"{}\">",
        corners(line.bbox),
        u8::from(line.is_vertical()),
        numbers(&[line.direction.x, line.direction.y])
    )?;
    let chars = page.line_chars(line);
    for run in chars.chunk_by(|a, b| a.font == b.font && a.size == b.size) {
        let Some(first) = run.first() else {
            continue;
        };
        writeln!(
            out,
            "<font name=\"{}\" size=\"{}\">",
            escape_attribute(font_name(page.font(first.font))),
            number(first.size)
        )?;
        for ch in run {
            let Quad { ul, ur, ll, lr } = ch.quad;
            writeln!(
                out,
                "<char quad=\"{}\" x=\"{}\" y=\"{}\" color=\"{}\" c=\"{}\"/>",
                numbers(&[ul.x, ul.y, ur.x, ur.y, ll.x, ll.y, lr.x, lr.y]),
                number(ch.origin.x),
                number(ch.origin.y),
                hex(ch.color),
                escape_attribute(ch.c.encode_utf8(&mut [0; 4]))
            )?;
        }
        writeln!(out, "</font>")?;
    }
    writeln!(out, "</line>")
}

fn corners(area: Rect) -> String {
    numbers(&[area.x0, area.y0, area.x1, area.y1])
}

fn numbers(values: &[f32]) -> String {
    let values: Vec<String> = values.iter().map(|value| number(*value)).collect();
    values.join(" ")
}
