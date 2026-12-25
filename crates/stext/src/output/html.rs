//! HTML that keeps the place of every line.

use std::io::{self, Write};

use rupdf_core::Point;
use rupdf_core::number::format_real_f32 as number;
use rupdf_core::xml::{escape_attribute, escape_text};

use super::{ImageOutput, OutputOptions, family, font_name, hex, image, string};
use crate::frame::{Extent, Frame};
use crate::{BlockContent, ImageBlock, Line, Style, TextChar, TextPage};

pub(super) fn write(
    out: &mut dyn Write,
    page: &TextPage,
    page_number: usize,
    options: &OutputOptions,
) -> io::Result<()> {
    let bounds = page.bounds();
    writeln!(
        out,
        "<div id=\"page{page_number}\" style=\"position:relative;width:{}pt;height:{}pt;\
         background-color:white\">",
        number(bounds.width()),
        number(bounds.height())
    )?;
    // Every line has its own place, so nothing depends on the blocks around it.
    for block in page.all_blocks() {
        match &block.content {
            BlockContent::Text(text) => {
                for line in page.block_lines(text) {
                    write_line(out, page, line)?;
                }
            }
            BlockContent::Image(block) => write_image(out, page, block, options)?,
            BlockContent::Vector(_) | BlockContent::Structure(_) | BlockContent::Grid(_) => {}
        }
    }
    writeln!(out, "</div>")
}

/// Returns the place of a point as CSS properties.
fn place(page: &TextPage, corner: Point) -> String {
    let bounds = page.bounds();
    format!(
        "top:{}pt;left:{}pt",
        number(corner.y - bounds.y0),
        number(corner.x - bounds.x0)
    )
}

fn write_line(out: &mut dyn Write, page: &TextPage, line: &Line) -> io::Result<()> {
    let chars = page.line_chars(line);
    let frame = line.frame();
    let extent = chars.iter().fold(Extent::INVALID, |all, ch| {
        all.enclose(frame.extent(ch.quad))
    });
    if chars.is_empty() {
        return Ok(());
    }
    let mut style = String::from("position:absolute;white-space:pre;margin:0;padding:0;");
    style.push_str(&place(page, frame.quad(extent, line.is_vertical()).ul));
    style.push_str(&format!(";line-height:{}pt", number(extent.v1 - extent.v0)));
    // Vertical text that runs down the page needs no turning.
    let straight = if line.is_vertical() {
        style.push_str(";writing-mode:vertical-rl");
        Point::new(0.0, 1.0)
    } else {
        Frame::HORIZONTAL.along
    };
    if line.direction != straight {
        let angle = line.direction.y.atan2(line.direction.x) - straight.y.atan2(straight.x);
        style.push_str(&format!(
            ";transform-origin:0 0;transform:rotate({}deg)",
            number(angle.to_degrees())
        ));
    }
    let is_rtl = chars.iter().map(|ch| ch.bidi_level).min().unwrap_or(0) % 2 == 1;
    let direction = if is_rtl { " dir=\"rtl\"" } else { "" };
    write!(out, "<p{direction} style=\"{style}\">")?;
    for span in page.spans(line) {
        let Some(chars) = page.chars().get(span.start as usize..span.end as usize) else {
            continue;
        };
        if let Some(first) = chars.first() {
            write!(
                out,
                "<span style=\"{}\">{}</span>",
                css(page, first),
                escape_text(&string(chars))
            )?;
        }
    }
    writeln!(out, "</p>")
}

/// Returns the look of a character as CSS properties.
fn css(page: &TextPage, ch: &TextChar) -> String {
    let font = page.font(ch.font);
    // Only characters that cannot end the attribute or the property.
    let name: String = font_name(font)
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
        .collect();
    let family = family(font);
    let mut css = if name.is_empty() {
        format!("font-family:{family}")
    } else if name.contains(' ') || name.starts_with(|c: char| !c.is_alphabetic()) {
        format!("font-family:'{name}',{family}")
    } else {
        format!("font-family:{name},{family}")
    };
    css.push_str(&format!(";font-size:{}pt", number(ch.size)));
    for (style, property) in [
        (Style::BOLD, ";font-weight:bold"),
        (Style::ITALIC, ";font-style:italic"),
        (Style::HIGHLIGHT, ";background-color:yellow"),
    ] {
        if ch.style.contains(style) {
            css.push_str(property);
        }
    }
    let lines: Vec<&str> = [
        (Style::UNDERLINE, "underline"),
        (Style::STRIKEOUT, "line-through"),
    ]
    .into_iter()
    .filter_map(|(style, name)| ch.style.contains(style).then_some(name))
    .collect();
    if !lines.is_empty() {
        css.push_str(";text-decoration:");
        css.push_str(&lines.join(" "));
    }
    let color = hex(ch.color);
    if color != "#000000" {
        css.push_str(";color:");
        css.push_str(&color);
    }
    css
}

fn write_image(
    out: &mut dyn Write,
    page: &TextPage,
    block: &ImageBlock,
    options: &OutputOptions,
) -> io::Result<()> {
    let matrix = block.transform;
    let (width, height) = (matrix.a.hypot(matrix.b), matrix.c.hypot(matrix.d));
    let address = match options.images {
        ImageOutput::Embed => {
            image::data_uri(&block.image, page.stencil_color(block), options.image_limit)
        }
        ImageOutput::Describe => None,
    };
    let Some(address) = address.filter(|_| width > 0.0 && height > 0.0) else {
        return Ok(());
    };
    // The image space has its top row at y = 1, but CSS counts downward from the top row.
    let corner = Point::new(matrix.c + matrix.e, matrix.d + matrix.f);
    write!(
        out,
        "<img alt=\"{}\" style=\"position:absolute;{};width:{}pt;height:{}pt",
        escape_attribute(block.alternate.as_deref().unwrap_or("")),
        place(page, corner),
        number(width),
        number(height)
    )?;
    let turned = [
        matrix.a / width,
        matrix.b / width,
        -matrix.c / height,
        -matrix.d / height,
    ];
    if turned != [1.0, 0.0, 0.0, 1.0] {
        let [a, b, c, d] = turned.map(number);
        write!(
            out,
            ";transform-origin:0 0;transform:matrix({a},{b},{c},{d},0,0)"
        )?;
    }
    writeln!(out, "\" src=\"{address}\"/>")
}
