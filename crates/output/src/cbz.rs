//! Comic book archives: a ZIP file with one picture per page.

use std::io::Write;

use rupdf_codec::image::encode::BandFormat;
use rupdf_core::options::Options;
use rupdf_display::DisplayList;

use crate::pages::{Context, PageExtras, PageWriter};
use crate::params::take_choice;
use crate::raster::{Abilities, Colors, Drawing, Encoding};
use crate::{OutputError, OutputFormat, Sink, ZipMethod, ZipWriter};

struct ComicWriter {
    drawing: Drawing,
    encoding: Encoding,
    extension: &'static str,
    zip: ZipWriter<Box<dyn Write + Send>>,
    count: usize,
}

pub(crate) fn writer(
    _format: OutputFormat,
    options: &mut Options,
    context: Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    let choices = [("png", false), ("jpeg", true)];
    let is_jpeg = take_choice(options, "image-format", &choices, "png or jpeg")?;
    let (encoding, extension) = if is_jpeg == Some(true) {
        (Encoding::jpeg(options)?, "jpg")
    } else {
        (Encoding::Bands(BandFormat::Png), "png")
    };
    let abilities = Abilities {
        colors: &[Colors::Rgb, Colors::Gray],
        alpha: false,
        deep: false,
        spots: false,
        // Sharp on most tablets, at a third of the size of 300.
        resolution: 150.0,
    };
    Ok(Box::new(ComicWriter {
        drawing: Drawing::take(options, &context, abilities)?,
        encoding,
        extension,
        zip: ZipWriter::new(sink.into_single()?),
        count: 0,
    }))
}

impl PageWriter for ComicWriter {
    fn page(&mut self, page: &DisplayList, _extras: &PageExtras) -> Result<(), OutputError> {
        let job = self.drawing.prepare(page)?;
        // The archive needs the size of each picture first, so one picture is held in memory.
        let mut picture = Vec::new();
        self.encoding.write(job, page, &mut picture)?;
        self.count += 1;
        let name = format!("page-{:04}.{}", self.count, self.extension);
        Ok(self.zip.add(&name, &picture, ZipMethod::Stored)?)
    }

    fn finish(self: Box<Self>) -> Result<(), OutputError> {
        self.zip.finish()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rupdf_core::archive;

    use super::*;
    use crate::raster::tests::half_black;
    use crate::{WriterOptions, create_writer};

    #[test]
    fn archives_hold_one_picture_per_page() {
        for (options, names, start) in [
            ("", ["page-0001.png", "page-0002.png"], &b"\x89PNG"[..]),
            (
                "image-format=jpeg",
                ["page-0001.jpg", "page-0002.jpg"],
                &b"\xff\xd8"[..],
            ),
        ] {
            let (sink, buffer) = Sink::memory();
            let options = WriterOptions::parse(options).expect("valid options");
            let mut writer = create_writer(OutputFormat::Cbz, options, sink).expect("writer");
            for _ in 0..2 {
                writer.add_page(&half_black(8.0, 4.0)).expect("page");
            }
            writer.finish().expect("end");
            let zip = archive::open(buffer.take().into()).expect("a ZIP file");
            assert_eq!(zip.names(), names);
            let picture = zip.read(names[1], 1 << 20).expect("picture");
            assert!(picture.starts_with(start));
        }
    }
}
