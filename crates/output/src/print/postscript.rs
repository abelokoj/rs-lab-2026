//! PostScript level 3 with one image per page, following the document structuring conventions.

use std::io::{self, Write};

use rupdf_codec::encode_ascii85;
use rupdf_core::number::format_real_f32;
use rupdf_core::options::Options;
use rupdf_display::DisplayList;

use super::{abilities, size_in_points};
use crate::deflate::Deflater;
use crate::pages::{Context, DocumentInfo, PageExtras, PageWriter};
use crate::raster::{Colors, Drawing};
use crate::{OutputError, Sink};

struct PostScriptWriter {
    drawing: Drawing,
    title: Option<String>,
    pages: usize,
    is_started: bool,
    out: Box<dyn Write + Send>,
}

pub(super) fn writer(
    options: &mut Options,
    context: &Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    let colors = &[Colors::Rgb, Colors::Gray, Colors::Cmyk, Colors::Mono];
    Ok(Box::new(PostScriptWriter {
        drawing: Drawing::take(options, context, abilities(colors, 300.0))?,
        title: None,
        pages: 0,
        is_started: false,
        out: sink.into_single()?,
    }))
}

impl PostScriptWriter {
    fn start(&mut self) -> io::Result<()> {
        if self.is_started {
            return Ok(());
        }
        self.is_started = true;
        self.out.write_all(b"%!PS-Adobe-3.0\n")?;
        if let Some(title) = &self.title {
            // One line of printable ASCII, so that the comment cannot end early.
            let title: String = title
                .chars()
                .map(|c| if matches!(c, ' '..='~') { c } else { '?' })
                .take(200)
                .collect();
            writeln!(self.out, "%%Title: {title}")?;
        }
        self.out.write_all(
            b"%%Creator: RuPDF\n%%LanguageLevel: 3\n%%DocumentData: Clean7Bit\n\
              %%Pages: (atend)\n%%EndComments\n",
        )
    }
}

impl PageWriter for PostScriptWriter {
    fn set_info(&mut self, info: &DocumentInfo) {
        self.title.clone_from(&info.title);
    }

    fn page(&mut self, page: &DisplayList, _extras: &PageExtras) -> Result<(), OutputError> {
        let job = self.drawing.prepare(page)?;
        self.start()?;
        self.pages += 1;
        let (width, height) = size_in_points(&job.header);
        let (space, count) = match self.drawing.colors() {
            Colors::Gray | Colors::Mono => ("Gray", 1),
            Colors::Rgb => ("RGB", 3),
            Colors::Cmyk | Colors::MonoInks => ("CMYK", 4),
        };
        let (columns, rows) = (job.header.width, job.header.height);
        let (width, height) = (format_real_f32(width), format_real_f32(height));
        let decode = ["0 1"; 4][..count].join(" ");
        write!(
            self.out,
            "%%Page: {page} {page}\n\
             %%BeginPageSetup\n\
             << /PageSize [{width} {height}] /ImagingBBox null >> setpagedevice\n\
             %%EndPageSetup\n\
             save\n\
             {width} {height} scale\n\
             /Device{space} setcolorspace\n\
             << /ImageType 1 /Width {columns} /Height {rows} /BitsPerComponent {bits}\n\
             /Decode [{decode}] /ImageMatrix [{columns} 0 0 -{rows} 0 {rows}]\n\
             /DataSource currentfile /ASCII85Decode filter /FlateDecode filter >> image\n",
            page = self.pages,
            bits = job.header.bits_per_component,
        )?;
        let mut data = Deflater::zlib(Ascii85::new(&mut self.out));
        job.run(page, |band| Ok(data.write_all(band)?))?;
        data.finish()?.finish()?;
        self.out.write_all(b"\nrestore\nshowpage\n")?;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), OutputError> {
        self.start()?;
        write!(self.out, "%%Trailer\n%%Pages: {}\n%%EOF\n", self.pages)?;
        Ok(self.out.flush()?)
    }
}

/// Bytes on each line of text. A multiple of 4, so that lines can be coded one by one.
const LINE: usize = 60;

/// Writes bytes as printable text.
struct Ascii85<W> {
    out: W,
    pending: Vec<u8>,
}

impl<W: Write> Ascii85<W> {
    const fn new(out: W) -> Self {
        Self {
            out,
            pending: Vec::new(),
        }
    }

    fn line(out: &mut W, bytes: &[u8]) -> io::Result<()> {
        let text = encode_ascii85(bytes);
        // A line that starts with a percent sign could pass for a comment about the document.
        if text.first() == Some(&b'%') {
            out.write_all(b" ")?;
        }
        out.write_all(text.strip_suffix(b"~>").unwrap_or(&text))
    }

    fn finish(mut self) -> io::Result<()> {
        Self::line(&mut self.out, &self.pending)?;
        self.out.write_all(b"~>")
    }
}

impl<W: Write> Write for Ascii85<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(data);
        let whole = self.pending.len() - self.pending.len() % LINE;
        for line in self.pending[..whole].as_chunks::<LINE>().0 {
            Self::line(&mut self.out, line)?;
            self.out.write_all(b"\n")?;
        }
        self.pending.drain(..whole);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rupdf_codec::{Filter, Predictor, decode};

    use super::*;
    use crate::raster::tests::half_black;
    use crate::{OutputFormat, WriterOptions, create_writer};

    #[test]
    fn pages_hold_their_pixels() {
        let (sink, buffer) = Sink::memory();
        let options = WriterOptions::parse("resolution=72,colorspace=gray").expect("valid");
        let mut writer = create_writer(OutputFormat::PostScript, options, sink).expect("writer");
        let info = DocumentInfo {
            title: Some("a\nb".to_owned()),
            ..DocumentInfo::default()
        };
        writer.set_info(&info);
        writer.add_page(&half_black(300.0, 200.0)).expect("page");
        writer.finish().expect("end");
        let file = buffer.take();
        assert!(file.iter().all(u8::is_ascii));
        let file = String::from_utf8(file).expect("text");
        assert!(file.starts_with("%!PS-Adobe-3.0\n%%Title: a?b\n"));
        assert!(file.contains("%%Page: 1 1\n") && file.ends_with("%%Pages: 1\n%%EOF\n"));
        assert!(file.contains("/PageSize [300 200]"));
        let data = file.split_once(">> image\n").expect("an image").1;
        let data = data.split_once("\nrestore").expect("its end").0;
        let packed = decode(data.as_bytes(), &Filter::Ascii85, 1 << 20);
        let filter = Filter::Flate(Predictor::default());
        let pixels = decode(&packed.data, &filter, 1 << 20);
        assert_eq!((packed.error, pixels.error), (None, None));
        assert_eq!(pixels.data.len(), 60_000);
        assert_eq!((pixels.data[149], pixels.data[150]), (0, 255));
    }

    #[test]
    fn text_lines_never_look_like_comments() {
        // The four bytes whose first digit is a percent sign.
        let bytes = (4 * 85_u32.pow(4)).to_be_bytes().repeat(30);
        let mut text = Vec::new();
        let mut writer = Ascii85::new(&mut text);
        writer.write_all(&bytes).expect("memory");
        writer.finish().expect("memory");
        assert!(text.split(|b| *b == b'\n').all(|line| line[0] != b'%'));
        assert!(decode(&text, &Filter::Ascii85, 1000).data == bytes);
    }
}
