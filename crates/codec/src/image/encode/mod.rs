//! Image encoders.
//!
//! The functions here write a whole [`ImageData`]. [`band_encoder`] writes the simpler formats
//! a few rows at a time, for pictures that are too large to hold in memory.
//!
//! Formats differ in what they can hold. Palettes are looked up and premultiplied alpha is
//! divided out where needed. Formats without alpha show the image over white. Colors are never
//! converted: an image whose colors a format has no place for is refused. The orientation is
//! written to TIFF only, so turn the image first if it matters.

mod jpeg;
pub(crate) mod jpeg2000;
mod png;
mod pnm;
mod psd;
mod tiff;

use std::io::{self, Write};

use super::{AlphaMode, ImageData, SampleModel, depth_fits, wide_row};
use crate::CodecError;

pub use jpeg::jpeg;
pub use jpeg2000::{Jpeg2000Quality, jpeg2000};
pub use tiff::tiff;

/// A format that can be written a few rows at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BandFormat {
    /// PNG of any depth: gray, RGB or palette, with alpha, ICC profile and resolution.
    Png,
    /// PGM or PPM, or PBM for one-bit images.
    Pnm,
    /// PAM: gray, RGB, CMYK or any other inks, with alpha.
    Pam,
    /// PBM. Gray images are dithered to one bit.
    Pbm,
    /// PAM with CMYK inks dithered to full or none, which is what PKM files hold.
    Pkm,
    /// Photoshop document. Its rows are compressed in memory until the end, because the file
    /// needs one color after the other.
    Psd,
}

/// Writes an image a few rows at a time. See [`band_encoder`].
pub trait BandEncoder {
    /// Writes the next rows, from the top down.
    ///
    /// `rows` holds any number of whole rows of [`ImageData::row_bytes`] bytes each, with
    /// nothing between them.
    ///
    /// # Errors
    ///
    /// Fails if writing fails, if a row is incomplete, or if the image has fewer rows.
    fn write_rows(&mut self, rows: &[u8]) -> io::Result<()>;

    /// Ends the file.
    ///
    /// # Errors
    ///
    /// Fails if writing fails or if rows are missing.
    fn finish(self: Box<Self>) -> io::Result<()>;
}

/// Starts a file that is written a few rows at a time.
///
/// `header` describes the image. Its samples are not used, so [`ImageData::data`] may be empty.
///
/// # Errors
///
/// Fails if writing fails. If the format cannot hold such an image, the error holds a
/// [`CodecError`].
///
/// # Examples
///
/// ```
/// use rupdf_codec::image::encode::{BandFormat, band_encoder};
/// use rupdf_codec::image::{AlphaMode, ImageData, SampleModel};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let header = ImageData::new(2, 2, 8, SampleModel::Gray, AlphaMode::None, 100)?;
/// let mut file = Vec::new();
/// let mut encoder = band_encoder(&mut file, BandFormat::Pnm, &header)?;
/// encoder.write_rows(&[0, 50])?;
/// encoder.write_rows(&[100, 150])?;
/// encoder.finish()?;
/// assert_eq!(file, b"P5\n2 2\n255\n\x00\x32\x64\x96");
/// # Ok(())
/// # }
/// ```
pub fn band_encoder<'a, W: Write + 'a>(
    out: W,
    format: BandFormat,
    header: &ImageData,
) -> io::Result<Box<dyn BandEncoder + 'a>> {
    let encoder: Box<dyn BandEncoder + 'a> = match format {
        BandFormat::Png => Box::new(png::Encoder::new(out, header)?),
        BandFormat::Pnm => Box::new(pnm::Encoder::pnm(out, header)?),
        BandFormat::Pam => Box::new(pnm::Encoder::pam(out, header)?),
        BandFormat::Pbm => Box::new(pnm::Encoder::pbm(out, header)?),
        BandFormat::Pkm => Box::new(pnm::Encoder::pkm(out, header)?),
        BandFormat::Psd => Box::new(psd::Encoder::new(out, header)?),
    };
    Ok(encoder)
}

/// Encodes a PNG file.
///
/// # Errors
///
/// Fails if the image is not gray, RGB or a palette image, or if rows are missing.
pub fn png(image: &ImageData) -> Result<Vec<u8>, CodecError> {
    whole(image, BandFormat::Png)
}

/// Encodes a PBM, PGM or PPM file, whichever fits.
///
/// # Errors
///
/// Fails if the image is not gray, RGB or a palette image, or if rows are missing.
pub fn pnm(image: &ImageData) -> Result<Vec<u8>, CodecError> {
    whole(image, BandFormat::Pnm)
}

/// Encodes a PAM file.
///
/// # Errors
///
/// Fails if the image is in Lab, or if rows are missing.
pub fn pam(image: &ImageData) -> Result<Vec<u8>, CodecError> {
    whole(image, BandFormat::Pam)
}

/// Encodes a PBM file, dithering gray to one bit.
///
/// # Errors
///
/// Fails if the image is not gray, or if rows are missing.
pub fn pbm(image: &ImageData) -> Result<Vec<u8>, CodecError> {
    whole(image, BandFormat::Pbm)
}

/// Encodes a PKM file, dithering CMYK to one bit per ink.
///
/// # Errors
///
/// Fails if the image is not CMYK, or if rows are missing.
pub fn pkm(image: &ImageData) -> Result<Vec<u8>, CodecError> {
    whole(image, BandFormat::Pkm)
}

/// Encodes a Photoshop document, with transparency as a layer.
///
/// # Errors
///
/// Fails if a side is over 300 000 pixels or there are over 56 colors, or if rows are missing.
pub fn psd(image: &ImageData) -> Result<Vec<u8>, CodecError> {
    whole(image, BandFormat::Psd)
}

fn whole(image: &ImageData, format: BandFormat) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::new();
    write_whole(&mut out, image, format).map_err(|error| {
        // Writing to memory does not fail, so the reason is always one of ours.
        error
            .get_ref()
            .and_then(|error| error.downcast_ref::<CodecError>())
            .cloned()
            .unwrap_or(CodecError::Unsupported("image layout"))
    })?;
    Ok(out)
}

fn write_whole(out: &mut Vec<u8>, image: &ImageData, format: BandFormat) -> io::Result<()> {
    let mut encoder = band_encoder(out, format, image)?;
    for y in 0..image.height {
        encoder.write_rows(image.row(y).ok_or_else(|| refuse(MISSING_ROWS))?)?;
    }
    encoder.finish()
}

const MISSING_ROWS: CodecError = CodecError::Corrupt("image rows are missing");

fn refuse(error: CodecError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, error)
}

/// Checks that an image makes sense, since its fields can be set to anything.
fn check(image: &ImageData) -> Result<(), CodecError> {
    if image.width == 0 || image.height == 0 {
        return Err(CodecError::Corrupt("image has no pixels"));
    }
    if !depth_fits(image.bits_per_component, &image.model, image.alpha) {
        return Err(CodecError::Unsupported("sample depth"));
    }
    Ok(())
}

/// Splits bands into rows and counts them.
#[derive(Debug)]
struct Rows {
    row_bytes: usize,
    left: u32,
}

impl Rows {
    fn new(header: &ImageData) -> io::Result<Self> {
        check(header).map_err(refuse)?;
        Ok(Self {
            row_bytes: header.row_bytes(),
            left: header.height,
        })
    }

    fn split<'a>(
        &mut self,
        band: &'a [u8],
    ) -> io::Result<impl Iterator<Item = &'a [u8]> + use<'a>> {
        // `check` made sure that a row has at least one byte.
        let count = band.len() / self.row_bytes;
        let left = u32::try_from(count)
            .ok()
            .and_then(|count| self.left.checked_sub(count))
            .filter(|_| band.len().is_multiple_of(self.row_bytes))
            .ok_or_else(|| refuse(CodecError::Corrupt("rows do not fit the image")))?;
        self.left = left;
        Ok(band.chunks_exact(self.row_bytes))
    }

    fn finish(&self) -> io::Result<()> {
        if self.left == 0 {
            Ok(())
        } else {
            Err(refuse(MISSING_ROWS))
        }
    }
}

/// What a file format does with alpha.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AlphaUse {
    /// Stores it, with colors that are not multiplied by it.
    Straight,
    /// Has no place for it.
    OverWhite,
}

/// Brings rows into the form that a file format needs: no palette, no premultiplied alpha.
#[derive(Debug)]
struct Shape {
    /// The image without its samples.
    header: ImageData,
    alpha: AlphaUse,
    /// Rows can be copied as they are.
    direct: bool,
    wide: Vec<u16>,
    out: Vec<u8>,
}

impl Shape {
    fn new(image: &ImageData, alpha: AlphaUse) -> Self {
        let direct = match image.alpha {
            _ if matches!(image.model, SampleModel::Indexed { .. }) => false,
            _ if image.bits_per_component == 1 => false,
            AlphaMode::None => true,
            AlphaMode::Straight => alpha == AlphaUse::Straight,
            AlphaMode::Premultiplied => false,
        };
        Self {
            header: ImageData {
                model: image.model.clone(),
                data: Vec::new(),
                icc: None,
                ..*image
            },
            alpha,
            direct,
            wide: Vec::new(),
            out: Vec::new(),
        }
    }

    /// The colors that come out.
    fn model(&self) -> SampleModel {
        match &self.header.model {
            SampleModel::Indexed { .. } => SampleModel::Rgb,
            model => model.clone(),
        }
    }

    /// Bits per sample that come out: 8 or 16.
    fn bits(&self) -> u8 {
        self.header.bits_per_component.max(8)
    }

    fn has_alpha(&self) -> bool {
        self.header.alpha != AlphaMode::None && self.alpha == AlphaUse::Straight
    }

    /// Samples per pixel that come out.
    fn samples(&self) -> usize {
        self.model().components() + usize::from(self.has_alpha())
    }

    /// Converts a row.
    fn row<'a>(&'a mut self, row: &'a [u8]) -> &'a [u8] {
        if self.direct {
            return row;
        }
        let colors = self.model().components();
        let samples = colors + usize::from(self.header.alpha != AlphaMode::None);
        self.wide.resize(self.header.width as usize * samples, 0);
        wide_row(&self.header, row, &mut self.wide);

        let bits = self.bits();
        let max = (1_u32 << bits) - 1;
        self.out.clear();
        for pixel in self.wide.chunks_exact(samples) {
            // Without alpha there is nothing after the colors.
            let alpha = pixel.get(colors).map_or(max, |&alpha| u32::from(alpha));
            for (i, &value) in pixel[..colors].iter().enumerate() {
                let value = u32::from(value);
                // The products below stay under 2^32, since no factor is over 65535.
                let value = match (self.header.alpha, self.alpha) {
                    (AlphaMode::None, _) | (AlphaMode::Straight, AlphaUse::Straight) => value,
                    (AlphaMode::Premultiplied, AlphaUse::Straight) => (value * max + alpha / 2)
                        .checked_div(alpha)
                        .map_or(0, |value| value.min(max)),
                    (mode, AlphaUse::OverWhite) => {
                        let color = if mode == AlphaMode::Straight {
                            value * alpha / max
                        } else {
                            value
                        };
                        (color + white(&self.header.model, i, bits) * (max - alpha) / max).min(max)
                    }
                };
                push(&mut self.out, value, bits);
            }
            if self.has_alpha() {
                push(&mut self.out, alpha, bits);
            }
        }
        &self.out
    }
}

/// Sample `i` of white paper.
fn white(model: &SampleModel, i: usize, bits: u8) -> u32 {
    match model {
        SampleModel::Cmyk | SampleModel::Other(_) => 0,
        SampleModel::Lab if i > 0 => 1 << (bits - 1),
        _ => (1 << bits) - 1,
    }
}

fn push(out: &mut Vec<u8>, value: u32, bits: u8) {
    if bits == 16 {
        out.extend((value as u16).to_be_bytes());
    } else {
        out.push(value as u8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{DecodeOptions, decode_image};

    /// An image with every sample different from its neighbors.
    pub(super) fn picture(
        width: u32,
        height: u32,
        bits: u8,
        model: SampleModel,
        alpha: AlphaMode,
    ) -> ImageData {
        let mut image = ImageData::new(width, height, bits, model, alpha, 1 << 24).unwrap();
        let samples = image.samples_per_pixel();
        let has_alpha = alpha != AlphaMode::None;
        let bytes = usize::from(bits.div_ceil(8));
        for (i, byte) in image.data.iter_mut().enumerate() {
            // Alpha is opaque, so that nothing is lost where it is blended.
            *byte = if has_alpha && i / bytes % samples == samples - 1 {
                255
            } else {
                (i * 37 % 251) as u8
            };
        }
        image
    }

    pub(super) fn read(file: &[u8]) -> ImageData {
        decode_image(file, &DecodeOptions::default()).unwrap()
    }

    #[test]
    fn bands_and_whole_images_give_the_same_file() {
        let image = picture(5, 7, 8, SampleModel::Cmyk, AlphaMode::None);
        let gray = picture(5, 7, 8, SampleModel::Gray, AlphaMode::None);
        for (format, image) in [
            (BandFormat::Png, &gray),
            (BandFormat::Pnm, &gray),
            (BandFormat::Pam, &image),
            (BandFormat::Pbm, &gray),
            (BandFormat::Pkm, &image),
            (BandFormat::Psd, &image),
        ] {
            let mut file = Vec::new();
            let mut encoder = band_encoder(&mut file, format, image).unwrap();
            for band in image.data.chunks(image.stride * 3) {
                encoder.write_rows(band).unwrap();
            }
            encoder.finish().unwrap();
            assert_eq!(file, whole(image, format).unwrap());
        }
    }

    #[test]
    fn wrong_rows_are_refused() {
        let image = picture(5, 2, 8, SampleModel::Gray, AlphaMode::None);
        let mut encoder = band_encoder(io::sink(), BandFormat::Pnm, &image).unwrap();
        assert!(encoder.write_rows(&[0; 4]).is_err());
        assert!(encoder.write_rows(&[0; 15]).is_err());
        encoder.write_rows(&[0; 5]).unwrap();
        assert!(encoder.finish().is_err());

        let mut short = image.clone();
        short.data.pop();
        assert_eq!(pnm(&short), Err(MISSING_ROWS));
        let mut odd = image;
        odd.bits_per_component = 7;
        assert!(png(&odd).is_err());
        assert!(jpeg(&odd, 50).is_err());
        assert!(tiff(&odd).is_err());
        assert!(jpeg2000(&odd, Jpeg2000Quality::Lossless).is_err());
    }

    #[test]
    fn alpha_is_divided_out_or_blended() {
        let mut image =
            ImageData::new(1, 1, 8, SampleModel::Gray, AlphaMode::Premultiplied, 9).unwrap();
        image.data.copy_from_slice(&[50, 100]);
        assert_eq!(read(&png(&image).unwrap()).data, [128, 100]);
        assert_eq!(read(&pnm(&image).unwrap()).data, [205]);
        image.alpha = AlphaMode::Straight;
        image.data.copy_from_slice(&[200, 0]);
        assert_eq!(read(&pnm(&image).unwrap()).data, [255]);
    }
}
