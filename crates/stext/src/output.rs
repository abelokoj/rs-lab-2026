//! Writes extracted pages as text, HTML, XML, JSON, Markdown, and CSV.

use std::io::{self, Write};

use rupdf_core::ColorRgba8;

use crate::joined::TableJoiner;
use crate::{FlattenOptions, FontInfo, Style, Table, TextChar, TextPage, Tuning};

mod csv;
mod html;
mod image;
mod json;
mod markdown;
mod text;
mod xhtml;
mod xml;

/// A format in which pages can be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OutputFormat {
    /// Plain text, with the lines of the page. Pages are separated by form feeds.
    Text,
    /// Plain text without line breaks, one line for each page.
    FlatText,
    /// HTML that places every line where it is on the page.
    Html,
    /// XHTML with paragraphs, headings, lists, and tables, but not their places.
    Xhtml,
    /// Every character with its place, font, and color, as XML.
    Xml,
    /// Blocks and lines with their places and fonts, as JSON.
    Json,
    /// Paragraphs, headings, lists, and tables, as Markdown.
    Markdown,
    /// Only the tables, as comma-separated values.
    Csv,
}

/// What happens to images in formats that can hold them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ImageOutput {
    /// Images become part of the output, as `data:` addresses.
    #[default]
    Embed,
    /// Only the description of an image is written.
    Describe,
}

/// Settings for writing pages.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutputOptions {
    /// What happens to images.
    pub images: ImageOutput,
    /// Greatest size in bytes of a decoded image; larger ones are only described.
    pub image_limit: usize,
    /// Factor for the coordinates and font sizes in JSON.
    pub scale: f32,
    /// Decides when a table in CSV continues on the next page.
    pub tuning: Tuning,
}

impl Default for OutputOptions {
    fn default() -> Self {
        Self {
            images: ImageOutput::Embed,
            image_limit: 256 << 20,
            scale: 1.0,
            tuning: Tuning::DEFAULT,
        }
    }
}

/// Writes the pages of a document in one format.
///
/// # Examples
///
/// ```
/// use rupdf_stext::{OutputFormat, OutputOptions, TextPage, TextWriter};
///
/// # fn main() -> std::io::Result<()> {
/// let mut writer = TextWriter::new(Vec::new(), OutputFormat::Json, OutputOptions::default())?;
/// writer.write_page(&TextPage::default(), 0)?;
/// assert_eq!(writer.finish()?, b"{\"pages\":[{\"blocks\":[]}\n]}\n");
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct TextWriter<W> {
    out: W,
    format: OutputFormat,
    options: OutputOptions,
    has_pages: bool,
    has_tables: bool,
    has_markdown_blocks: bool,
    last_markdown_was_table: bool,
    joiner: TableJoiner,
}

impl<W: Write> TextWriter<W> {
    /// Writes what comes before the first page.
    ///
    /// # Errors
    ///
    /// Returns the errors of `out`.
    pub fn new(mut out: W, format: OutputFormat, options: OutputOptions) -> io::Result<Self> {
        let start = match format {
            OutputFormat::Html => {
                "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n<title></title>\n\
                 </head>\n<body>\n"
            }
            OutputFormat::Xhtml => {
                "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
                 <html xmlns=\"http://www.w3.org/1999/xhtml\">\n<head>\n<title></title>\n\
                 </head>\n<body>\n"
            }
            OutputFormat::Xml => "<?xml version=\"1.0\"?>\n<document>\n",
            OutputFormat::Json => "{\"pages\":[",
            OutputFormat::Text
            | OutputFormat::FlatText
            | OutputFormat::Markdown
            | OutputFormat::Csv => "",
        };
        out.write_all(start.as_bytes())?;
        Ok(Self {
            out,
            format,
            options,
            has_pages: false,
            has_tables: false,
            has_markdown_blocks: false,
            last_markdown_was_table: false,
            joiner: TableJoiner::default(),
        })
    }

    /// Writes a page. `number` becomes part of its name in HTML and XML.
    ///
    /// In CSV and Markdown, a table that continues the last one of the page before is written as
    /// one table, and a repeated header is left out.
    ///
    /// # Errors
    ///
    /// Returns the errors of `out`.
    pub fn write_page(&mut self, page: &TextPage, number: usize) -> io::Result<()> {
        let is_first = !std::mem::replace(&mut self.has_pages, true);
        match self.format {
            OutputFormat::Csv => return self.write_tables(page),
            OutputFormat::Markdown => {
                let continued = self.joiner.next_page(page, &self.options.tuning);
                return markdown::write_joined(
                    &mut self.out,
                    page,
                    &self.options,
                    &mut self.has_markdown_blocks,
                    &mut self.last_markdown_was_table,
                    continued,
                );
            }
            OutputFormat::Text if !is_first => self.out.write_all(b"\x0c")?,
            OutputFormat::Json if !is_first => self.out.write_all(b",")?,
            _ => {}
        }
        page.write_to(&mut self.out, self.format, number, &self.options)
    }

    fn write_tables(&mut self, page: &TextPage) -> io::Result<()> {
        let mut continued = self.joiner.next_page(page, &self.options.tuning);
        for table in page.tables() {
            let repeated = continued.take();
            if self.has_tables && repeated.is_none() {
                self.out.write_all(b"\r\n")?;
            }
            self.has_tables = true;
            csv::write(&mut self.out, page, table, repeated.unwrap_or(0))?;
        }
        Ok(())
    }

    /// Writes what comes after the last page, and returns the output.
    ///
    /// # Errors
    ///
    /// Returns the errors of the output.
    pub fn finish(mut self) -> io::Result<W> {
        let end = match self.format {
            OutputFormat::Html | OutputFormat::Xhtml => "</body>\n</html>\n",
            OutputFormat::Xml => "</document>\n",
            OutputFormat::Json => "]}\n",
            OutputFormat::Text
            | OutputFormat::FlatText
            | OutputFormat::Markdown
            | OutputFormat::Csv => "",
        };
        self.out.write_all(end.as_bytes())?;
        self.out.flush()?;
        Ok(self.out)
    }
}

impl TextPage {
    /// Writes this page alone, without the start and end of a document.
    ///
    /// # Errors
    ///
    /// Returns the errors of `out`.
    pub fn write_to(
        &self,
        out: &mut dyn Write,
        format: OutputFormat,
        number: usize,
        options: &OutputOptions,
    ) -> io::Result<()> {
        match format {
            OutputFormat::Text => text::write(out, self, self.blocks()),
            OutputFormat::FlatText => {
                writeln!(out, "{}", self.flatten(&FlattenOptions::default()).as_str())
            }
            OutputFormat::Html => html::write(out, self, number, options),
            OutputFormat::Xhtml => xhtml::write(out, self, number, options),
            OutputFormat::Xml => xml::write(out, self, number),
            OutputFormat::Json => json::write(out, self, options.scale),
            OutputFormat::Markdown => markdown::write(out, self, options),
            OutputFormat::Csv => {
                for (index, table) in self.tables().enumerate() {
                    if index > 0 {
                        out.write_all(b"\r\n")?;
                    }
                    csv::write(out, self, table, 0)?;
                }
                Ok(())
            }
        }
    }

    /// Writes one table of this page as comma-separated values.
    ///
    /// The text of a merged cell is only in its first place.
    ///
    /// # Errors
    ///
    /// Returns the errors of `out`.
    pub fn write_table(&self, table: &Table, out: &mut dyn Write) -> io::Result<()> {
        csv::write(out, self, table, 0)
    }

    /// Writes a range of characters as HTML paragraphs, for example to copy a selection.
    ///
    /// # Errors
    ///
    /// Returns the errors of `out`.
    pub fn write_selection(
        &self,
        chars: std::ops::Range<u32>,
        out: &mut dyn Write,
    ) -> io::Result<()> {
        xhtml::write_selection(out, self, chars)
    }
}

/// Returns the general CSS family of a font.
fn family(font: Option<&FontInfo>) -> &'static str {
    let style = font.map_or(Style::default(), |font| font.style);
    if style.contains(Style::MONOSPACE) {
        "monospace"
    } else if style.contains(Style::SERIF) {
        "serif"
    } else {
        "sans-serif"
    }
}

/// Returns the name of a font without the tag of a subset, such as `ABCDEF+`.
fn font_name(font: Option<&FontInfo>) -> &str {
    let name = font.map_or("", |font| font.name.as_str());
    match name.split_once('+') {
        Some((tag, rest)) if tag.len() == 6 && tag.bytes().all(|b| b.is_ascii_uppercase()) => rest,
        _ => name,
    }
}

fn hex(color: ColorRgba8) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b)
}

fn string(chars: &[TextChar]) -> String {
    chars.iter().map(|ch| ch.c).collect()
}
