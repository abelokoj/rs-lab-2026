//! Image files with one page each.

use std::io::Write;

use rupdf_codec::image::encode::{BandFormat, Jpeg2000Quality, band_encoder, jpeg, jpeg2000, tiff};
use rupdf_core::options::Options;
use rupdf_display::DisplayList;

use super::{Abilities, Colors, Drawing, Job};
use crate::pages::{Context, PageExtras, PageWriter};
use crate::params::take_integer;
use crate::sink::{PageFiles, Repeat};
use crate::{OutputError, OutputFormat, Sink};

/// Good enough that few people see a difference.
const QUALITY: u8 = 90;

/// How the pixels of a page are stored.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Encoding {
    Bands(BandFormat),
    Jpeg(u8),
    Jpeg2000(Jpeg2000Quality),
    Tiff,
}

impl Encoding {
    pub(crate) fn jpeg(options: &mut Options) -> Result<Self, OutputError> {
        Ok(Self::Jpeg(take_quality(options)?.unwrap_or(QUALITY)))
    }

    /// Draws a page and writes it as one image file.
    pub(crate) fn write(
        self,
        job: Job,
        page: &DisplayList,
        out: &mut dyn Write,
    ) -> Result<(), OutputError> {
        let file = match self {
            Self::Bands(format) => {
                let mut encoder = band_encoder(out, format, &job.header)?;
                job.run(page, |rows| Ok(encoder.write_rows(rows)?))?;
                return Ok(encoder.finish()?);
            }
            Self::Jpeg(quality) => jpeg(&job.image(page)?, quality)?,
            Self::Jpeg2000(quality) => jpeg2000(&job.image(page)?, quality)?,
            Self::Tiff => tiff(&job.image(page)?)?,
        };
        Ok(out.write_all(&file)?)
    }
}

fn take_quality(options: &mut Options) -> Result<Option<u8>, OutputError> {
    let quality = take_integer(options, "quality", 1..=100, "a whole number from 1 to 100")?;
    Ok(quality.map(|quality| quality as u8))
}

fn take_encoding(format: OutputFormat, options: &mut Options) -> Result<Encoding, OutputError> {
    Ok(match format {
        OutputFormat::Png => Encoding::Bands(BandFormat::Png),
        OutputFormat::Jpeg => Encoding::jpeg(options)?,
        OutputFormat::Jpeg2000 => {
            let quality = take_quality(options)?.unwrap_or(QUALITY);
            Encoding::Jpeg2000(match options.take_bool("lossless")? {
                Some(true) => Jpeg2000Quality::Lossless,
                _ => Jpeg2000Quality::Lossy(quality),
            })
        }
        OutputFormat::Tiff => Encoding::Tiff,
        OutputFormat::Psd => Encoding::Bands(BandFormat::Psd),
        OutputFormat::Pam => Encoding::Bands(BandFormat::Pam),
        OutputFormat::Pkm => Encoding::Bands(BandFormat::Pkm),
        // One-bit pictures become PBM.
        OutputFormat::Pnm | OutputFormat::Pgm | OutputFormat::Ppm | OutputFormat::Pbm => {
            Encoding::Bands(BandFormat::Pnm)
        }
        _ => return Err(OutputError::Unsupported("this format as an image file")),
    })
}

const fn abilities(format: OutputFormat) -> Abilities {
    let colors: &'static [Colors] = match format {
        OutputFormat::Jpeg | OutputFormat::Jpeg2000 | OutputFormat::Psd | OutputFormat::Pam => {
            &[Colors::Rgb, Colors::Gray, Colors::Cmyk]
        }
        OutputFormat::Tiff => &[Colors::Rgb, Colors::Gray, Colors::Cmyk, Colors::Mono],
        OutputFormat::Pgm => &[Colors::Gray],
        OutputFormat::Ppm => &[Colors::Rgb],
        OutputFormat::Pbm => &[Colors::Mono],
        OutputFormat::Pkm => &[Colors::MonoInks],
        _ => &[Colors::Rgb, Colors::Gray, Colors::Mono],
    };
    Abilities {
        colors,
        alpha: matches!(
            format,
            OutputFormat::Png
                | OutputFormat::Jpeg2000
                | OutputFormat::Tiff
                | OutputFormat::Psd
                | OutputFormat::Pam
        ),
        deep: !matches!(format, OutputFormat::Jpeg),
        spots: matches!(
            format,
            OutputFormat::Tiff | OutputFormat::Psd | OutputFormat::Pam
        ),
        resolution: 72.0,
    }
}

/// Writes one image file per page.
struct ImageWriter {
    drawing: Drawing,
    encoding: Encoding,
    files: PageFiles,
    repeat: Repeat,
}

pub(crate) fn writer(
    format: OutputFormat,
    options: &mut Options,
    context: Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    Ok(Box::new(ImageWriter {
        encoding: take_encoding(format, options)?,
        drawing: Drawing::take(options, &context, abilities(format))?,
        files: sink.into_pages(),
        // Files of the PNM family may simply follow each other.
        repeat: match format {
            OutputFormat::Pnm
            | OutputFormat::Pgm
            | OutputFormat::Ppm
            | OutputFormat::Pam
            | OutputFormat::Pbm
            | OutputFormat::Pkm => Repeat::Allowed,
            _ => Repeat::Refused,
        },
    }))
}

impl PageWriter for ImageWriter {
    fn page(&mut self, page: &DisplayList, _extras: &PageExtras) -> Result<(), OutputError> {
        let job = self.drawing.prepare(page)?;
        let mut out = self.files.next(self.repeat)?;
        self.encoding.write(job, page, &mut out)?;
        Ok(out.flush()?)
    }

    fn finish(self: Box<Self>) -> Result<(), OutputError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rupdf_codec::image::{
        DecodeOptions, ImageFormat, SampleModel, decode_image_checked, detect,
    };

    use super::super::tests::half_black;
    use super::*;
    use crate::{WriterOptions, create_writer};

    fn write(format: OutputFormat, options: &str) -> Vec<u8> {
        let (sink, buffer) = Sink::memory();
        let options = WriterOptions::parse(options).expect("valid options");
        let mut writer = create_writer(format, options, sink).expect("writer");
        writer.add_page(&half_black(40.0, 20.0)).expect("page");
        writer.finish().expect("end");
        buffer.take()
    }

    #[test]
    fn files_decode_to_the_page() {
        for (format, options, kind, model) in [
            (OutputFormat::Png, "", ImageFormat::Png, SampleModel::Rgb),
            (
                OutputFormat::Jpeg,
                "colorspace=cmyk,quality=100",
                ImageFormat::Jpeg,
                SampleModel::Cmyk,
            ),
            (
                OutputFormat::Jpeg2000,
                "lossless,colorspace=gray",
                ImageFormat::Jpeg2000,
                SampleModel::Gray,
            ),
            (
                OutputFormat::Tiff,
                "colorspace=mono",
                ImageFormat::Tiff,
                SampleModel::Gray,
            ),
            (
                OutputFormat::Psd,
                "colorspace=cmyk",
                ImageFormat::Psd,
                SampleModel::Cmyk,
            ),
            (
                OutputFormat::Pam,
                "colorspace=cmyk",
                ImageFormat::Pnm,
                SampleModel::Cmyk,
            ),
            (OutputFormat::Pbm, "", ImageFormat::Pnm, SampleModel::Gray),
        ] {
            let file = write(format, options);
            assert_eq!(detect(&file), Some(kind));
            let decoded = decode_image_checked(&file, &DecodeOptions::default()).expect("image");
            assert_eq!(decoded.error, None);
            let image = decoded.image;
            assert_eq!((image.width, image.height), (40, 20), "{format:?}");
            assert_eq!(image.model, model, "{format:?}");
        }
    }

    #[test]
    fn ink_dots_are_full_or_none() {
        let file = write(OutputFormat::Pkm, "halftone=screen");
        let samples = &file[file.len() - 40 * 20 * 4..];
        assert!(samples.iter().all(|sample| [0, 1, 255].contains(sample)));
        assert!(samples.iter().any(|sample| *sample > 0));
    }

    #[test]
    fn streams_hold_one_png_but_many_pgm_files() {
        for (format, fits) in [(OutputFormat::Png, false), (OutputFormat::Pgm, true)] {
            let (sink, _) = Sink::memory();
            let mut writer = create_writer(format, WriterOptions::default(), sink).expect("writer");
            let page = half_black(4.0, 2.0);
            writer.add_page(&page).expect("first page");
            assert_eq!(writer.add_page(&page).is_ok(), fits, "{format:?}");
        }
    }
}
