//! `PCLm`: a PDF file whose pages are strips of pixels in the order in which they are printed.
//!
//! Printers read such a file from start to end, so each page comes before its strips, and
//! everything they do not need comes last.

use std::io::{self, Write};

use rupdf_codec::image::ImageData;
use rupdf_codec::image::encode::jpeg;
use rupdf_codec::{encode_flate, encode_run_length};
use rupdf_core::number::format_real_f32;
use rupdf_core::options::Options;
use rupdf_display::DisplayList;

use super::{abilities, size_in_points};
use crate::pages::{Context, PageExtras, PageWriter};
use crate::params::{take_choice, take_integer};
use crate::raster::{Colors, Drawing};
use crate::{OutputError, Sink};

/// Rows per strip that printers with this format accept.
const STRIP_HEIGHT: u32 = 16;
/// Object numbers that are known before any page is.
const CATALOG: usize = 1;
const PAGES: usize = 2;

#[derive(Debug, Clone, Copy)]
enum Compression {
    None,
    Flate,
    RunLength,
    Jpeg(u8),
}

struct PclmWriter {
    drawing: Drawing,
    compression: Compression,
    strip_height: u32,
    out: Box<dyn Write + Send>,
    position: u64,
    /// Where each object starts, from object 1.
    offsets: Vec<u64>,
    /// Object numbers of the pages.
    pages: Vec<usize>,
}

pub(super) fn writer(
    options: &mut Options,
    context: &Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    let quality = take_integer(options, "quality", 1..=100, "a whole number from 1 to 100")?;
    let choices = [
        ("none", Compression::None),
        ("flate", Compression::Flate),
        ("rle", Compression::RunLength),
        ("jpeg", Compression::Jpeg(quality.unwrap_or(90) as u8)),
    ];
    let expected = "none, flate, rle, or jpeg";
    let compression = take_choice(options, "compression", &choices, expected)?;
    let strip_height = take_integer(options, "strip-height", 1..=65_535, "a number of rows")?;
    let mut writer = PclmWriter {
        drawing: Drawing::take(
            options,
            context,
            abilities(&[Colors::Rgb, Colors::Gray], 300.0),
        )?,
        compression: compression.unwrap_or(Compression::Flate),
        strip_height: strip_height.unwrap_or(STRIP_HEIGHT),
        out: sink.into_single()?,
        position: 0,
        offsets: vec![0; PAGES],
        pages: Vec::new(),
    };
    writer.write(b"%PDF-1.7\n%PCLm 1.0\n")?;
    Ok(Box::new(writer))
}

impl PclmWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.position += data.len() as u64;
        self.out.write_all(data)
    }

    /// Writes the next object and returns its number.
    fn object(&mut self, body: &str) -> io::Result<usize> {
        self.offsets.push(self.position);
        let number = self.offsets.len();
        self.write(format!("{number} 0 obj\n{body}\nendobj\n").as_bytes())?;
        Ok(number)
    }

    fn stream(&mut self, entries: &str, data: &[u8]) -> io::Result<()> {
        self.offsets.push(self.position);
        let number = self.offsets.len();
        let length = data.len();
        let start = format!("{number} 0 obj\n<<{entries} /Length {length}>>\nstream\n");
        self.write(start.as_bytes())?;
        self.write(data)?;
        self.write(b"\nendstream\nendobj\n")
    }

    fn strip(&mut self, header: &ImageData, rows: &[u8]) -> Result<(), OutputError> {
        let count = rows.len() / header.stride;
        let (filter, data) = match self.compression {
            Compression::None => ("", rows.to_vec()),
            Compression::Flate => (" /Filter /FlateDecode", encode_flate(rows, 6)),
            Compression::RunLength => (" /Filter /RunLengthDecode", encode_run_length(rows)),
            Compression::Jpeg(quality) => {
                let picture = ImageData {
                    height: count as u32,
                    data: rows.to_vec(),
                    ..header.clone()
                };
                (" /Filter /DCTDecode", jpeg(&picture, quality)?)
            }
        };
        let space = match self.drawing.colors() {
            Colors::Gray => "Gray",
            _ => "RGB",
        };
        let entries = format!(
            "/Type /XObject /Subtype /Image /Width {} /Height {count} /ColorSpace /Device{space} \
             /BitsPerComponent 8{filter}",
            header.width
        );
        Ok(self.stream(&entries, &data)?)
    }
}

impl PageWriter for PclmWriter {
    fn page(&mut self, page: &DisplayList, _extras: &PageExtras) -> Result<(), OutputError> {
        let job = self.drawing.prepare(page)?;
        let header = &job.header;
        let (width, height) = size_in_points(header);
        let strips = header.height.div_ceil(self.strip_height);
        let number = self.offsets.len() + 1;
        let mut names = String::new();
        let mut content = String::new();
        let points = height / header.height as f32;
        for strip in 0..strips {
            let object = number + 2 + strip as usize;
            names.push_str(&format!(" /Image{strip} {object} 0 R"));
            let top = strip * self.strip_height;
            let bottom = (top + self.strip_height).min(header.height);
            content.push_str(&format!(
                "q {} 0 0 {} 0 {} cm /Image{strip} Do Q\n",
                format_real_f32(width),
                format_real_f32((bottom - top) as f32 * points),
                format_real_f32((header.height - bottom) as f32 * points),
            ));
        }
        let page_number = self.object(&format!(
            "<</Type /Page /Parent {PAGES} 0 R /MediaBox [0 0 {} {}] /Contents {} 0 R \
             /Resources <</XObject <<{names}>>>>>>",
            format_real_f32(width),
            format_real_f32(height),
            number + 1,
        ))?;
        self.pages.push(page_number);
        self.stream("", content.as_bytes())?;

        let size = header.stride.saturating_mul(self.strip_height as usize);
        let mut pending: Vec<u8> = Vec::new();
        job.run(page, |rows| {
            pending.extend_from_slice(rows);
            let whole = pending.len() - pending.len() % size;
            for strip in pending[..whole].chunks_exact(size) {
                self.strip(header, strip)?;
            }
            pending.drain(..whole);
            Ok(())
        })?;
        if !pending.is_empty() {
            self.strip(header, &pending)?;
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), OutputError> {
        let kids: String = self
            .pages
            .iter()
            .map(|page| format!("{page} 0 R "))
            .collect();
        for (number, body) in [
            (CATALOG, format!("<</Type /Catalog /Pages {PAGES} 0 R>>")),
            (
                PAGES,
                format!(
                    "<</Type /Pages /Count {} /Kids [{}]>>",
                    self.pages.len(),
                    kids.trim_end()
                ),
            ),
        ] {
            self.offsets[number - 1] = self.position;
            self.write(format!("{number} 0 obj\n{body}\nendobj\n").as_bytes())?;
        }
        let start = self.position;
        if start > 9_999_999_999 {
            return Err(OutputError::LimitExceeded("PCLm files of 10 GB"));
        }
        let count = self.offsets.len() + 1;
        let mut table = format!("xref\n0 {count}\n0000000000 65535 f \n");
        for offset in &self.offsets {
            table.push_str(&format!("{offset:010} 00000 n \n"));
        }
        table.push_str(&format!(
            "trailer\n<</Size {count} /Root {CATALOG} 0 R>>\nstartxref\n{start}\n%%EOF\n"
        ));
        self.write(table.as_bytes())?;
        Ok(self.out.flush()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster::tests::half_black;
    use crate::{OutputFormat, WriterOptions, create_writer};

    #[test]
    fn files_have_strips_and_a_correct_table() {
        for options in [
            "resolution=72,compression=none",
            "resolution=72,compression=jpeg,band-height=5",
        ] {
            let (sink, buffer) = Sink::memory();
            let options = WriterOptions::parse(options).expect("valid options");
            let mut writer = create_writer(OutputFormat::Pclm, options, sink).expect("writer");
            for _ in 0..2 {
                writer.add_page(&half_black(30.0, 40.0)).expect("page");
            }
            writer.finish().expect("end");
            let bytes = buffer.take();
            let file = String::from_utf8_lossy(&bytes);
            assert!(file.starts_with("%PDF-1.7\n%PCLm 1.0\n3 0 obj\n<</Type /Page "));
            // 40 rows take strips of 16, 16, and 8 rows.
            assert_eq!(file.matches("/Height 16 ").count(), 4);
            assert_eq!(file.matches("/Height 8 ").count(), 2);
            assert!(file.contains("q 30 0 0 8 0 0 cm /Image2 Do Q"));

            let find = |from: usize| {
                let digits = bytes[from..].iter().take_while(|b| b.is_ascii_digit());
                let text: String = digits.map(|b| char::from(*b)).collect();
                text.parse::<usize>().expect("a number")
            };
            let end = bytes.windows(10).rposition(|w| w == b"startxref\n");
            let table = find(end.expect("startxref") + 10);
            // Skip "xref\n0 13\n" and the free entry.
            let entries = table + 10 + 20;
            for number in 1..=12 {
                let offset = find(entries + (number - 1) * 20);
                assert_eq!(find(offset), number);
            }
        }
    }
}
