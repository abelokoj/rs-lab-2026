//! TIFF and `BigTIFF` decoder.
//!
//! [`directory`] reads the tags of a page. [`unpack`] undoes the compression of a strip or
//! tile. This file puts strips, tiles and planes together and converts colors.

mod directory;
mod old_jpeg;
mod unpack;

use self::directory::{Directory, File, tag};
use super::bytes::{half_to_f32, samples};
use super::jpeg::Transform;
use super::{
    AlphaMode, DecodeOptions, DecodedImage, ImageData, ImageFormat, ImageInfo, Outcome,
    SampleModel, checked_size, packed_stride,
};
use crate::CodecError;

const SHORT: CodecError = CodecError::Corrupt("TIFF data ends too soon");

/// `PhotometricInterpretation`: what the samples mean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Colors {
    WhiteIsZero,
    BlackIsZero,
    Rgb,
    Palette,
    Separated,
    YCbCr,
    /// Lab with signed a and b.
    CieLab,
    /// Lab with a and b offset by half the range.
    IccLab,
    /// Lab as in fax standards, with its own ranges.
    ItuLab,
}

/// `SampleFormat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Numbers {
    Unsigned,
    Signed,
    Float,
}

/// Size of an image or a part of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Size {
    width: u32,
    height: u32,
}

/// Everything about a page but its pixels.
#[derive(Debug, Clone)]
struct Page<'a> {
    file: File<'a>,
    size: Size,
    /// Size of a tile, or of a full strip.
    chunk: Size,
    offsets: Vec<u64>,
    byte_counts: Vec<u64>,
    compression: u32,
    /// Bits per sample. All samples of a page have the same.
    bits: u32,
    /// Samples per pixel in the file.
    samples: usize,
    /// Whether each sample has its own strips or tiles.
    planar: bool,
    numbers: Numbers,
    colors: Colors,
    predictor: u32,
    reversed_bits: bool,
    fax_options: u32,
    /// `YCbCrSubSampling`: luma samples per chroma sample, across and down.
    subsampling: (u32, u32),
    /// Weights of red, green and blue in luma.
    luma: [f32; 3],
    /// Sample values for black and white of each component.
    reference: [f32; 6],
    jpeg_tables: &'a [u8],
    /// Whether JPEG data has to be converted from `YCbCr`.
    jpeg_transform: Transform,
    model: SampleModel,
    alpha: AlphaMode,
    dpi: Option<(f32, f32)>,
    orientation: u8,
    icc: Option<&'a [u8]>,
}

/// Unpacked samples of a strip or tile, 16-bit ones big-endian.
#[derive(Debug, Clone, Default)]
struct Chunk {
    data: Vec<u8>,
    stride: usize,
    bits: u32,
    /// Samples per pixel in this chunk.
    samples: usize,
}

pub(super) fn info(data: &[u8]) -> Result<ImageInfo, CodecError> {
    let file = File::open(data)?;
    let pages = file.pages();
    let first = Directory::read(file, *pages.first().ok_or(SHORT)?)?;
    let page = Page::new(&first)?;
    Ok(ImageInfo {
        format: ImageFormat::Tiff,
        width: page.size.width,
        height: page.size.height,
        frames: pages.len(),
        bits_per_component: page.depth(),
        model: page.model,
        dpi: page.dpi,
    })
}

pub(super) fn decode(data: &[u8], options: &DecodeOptions) -> Outcome {
    let file = File::open(data)?;
    let at = *file
        .pages()
        .get(options.frame)
        .ok_or(CodecError::Corrupt("no such frame"))?;
    let directory = Directory::read(file, at)?;
    let page = Page::new(&directory)?;
    let mut image = ImageData::new(
        page.size.width,
        page.size.height,
        page.depth(),
        page.model.clone(),
        page.alpha,
        options.limit,
    )?;
    let whole = if page.compression == unpack::OLD_JPEG {
        old_jpeg::whole_image(&page, &directory, options.limit)
    } else {
        None
    };
    let error = if let Some((chunk, damage)) = whole {
        page.place(&[chunk], (0, 0), page.size, &mut image);
        damage
    } else {
        page.decode_chunks(&directory, options.limit, &mut image)?
    };
    image.dpi = page.dpi;
    image.orientation = page.orientation;
    image.icc = page.icc.map(<[u8]>::to_vec);
    Ok(DecodedImage { image, error })
}

impl<'a> Page<'a> {
    fn new(directory: &Directory<'a>) -> Result<Self, CodecError> {
        let side = |tag| {
            directory
                .number(tag)
                .and_then(|side| u32::try_from(side).ok())
                .filter(|&side| side > 0)
        };
        let size = Size {
            width: side(tag::WIDTH).ok_or(CodecError::Corrupt("TIFF has no width"))?,
            height: side(tag::HEIGHT).ok_or(CodecError::Corrupt("TIFF has no height"))?,
        };
        let small = |tag, default| {
            directory
                .number(tag)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(default)
        };
        let chunk = match (side(tag::TILE_WIDTH), side(tag::TILE_HEIGHT)) {
            (Some(width), Some(height)) => Size { width, height },
            _ => Size {
                width: size.width,
                height: side(tag::ROWS_PER_STRIP).map_or(size.height, |n| n.min(size.height)),
            },
        };
        let offsets = directory
            .numbers(tag::TILE_OFFSETS)
            .or_else(|| directory.numbers(tag::STRIP_OFFSETS))
            .unwrap_or_default();
        let byte_counts = directory
            .numbers(tag::TILE_BYTE_COUNTS)
            .or_else(|| directory.numbers(tag::STRIP_BYTE_COUNTS))
            .unwrap_or_default();

        let compression = small(tag::COMPRESSION, 1);
        let mut samples = small(tag::SAMPLES_PER_PIXEL, 1) as usize;
        let all_bits = directory.numbers(tag::BITS_PER_SAMPLE).unwrap_or(vec![1]);
        let mut bits = all_bits.first().copied().unwrap_or(1) as u32;
        if all_bits.iter().any(|&other| other != u64::from(bits)) {
            return Err(CodecError::Unsupported("TIFF samples of different depths"));
        }
        let mut numbers = match small(tag::SAMPLE_FORMAT, 1) {
            2 => Numbers::Signed,
            3 => Numbers::Float,
            _ => Numbers::Unsigned,
        };
        let mut planar = small(tag::PLANAR, 1) == 2 && samples > 1;
        let default_colors = if samples >= 3 { 2 } else { 0 };
        let mut colors = match small(tag::PHOTOMETRIC, default_colors) {
            0 => Colors::WhiteIsZero,
            1 | 4 | 32_844 => Colors::BlackIsZero,
            2 | 34_892 => Colors::Rgb,
            3 => Colors::Palette,
            5 => Colors::Separated,
            6 => Colors::YCbCr,
            8 => Colors::CieLab,
            9 => Colors::IccLab,
            10 => Colors::ItuLab,
            32_845 => Colors::Rgb,
            _ => return Err(CodecError::Unsupported("TIFF colors")),
        };
        if unpack::is_sgi_log(compression) {
            // These tags describe what a library may turn the data into. The data itself is
            // always the same, and it is unpacked to RGB or gray.
            if compression == unpack::SGI_LOG_24 {
                colors = Colors::Rgb;
            }
            samples = if colors == Colors::Rgb { 3 } else { 1 };
            planar = false;
            bits = 16;
            numbers = Numbers::Unsigned;
        }
        let mut jpeg_transform = Transform::Never;
        if unpack::is_jpeg(compression) && colors == Colors::YCbCr && !planar && samples == 3 {
            jpeg_transform = Transform::Always;
            colors = Colors::Rgb;
        }
        let depth_fits = match numbers {
            Numbers::Float => matches!(bits, 16 | 32 | 64),
            _ => matches!(bits, 1..=16 | 24 | 32),
        };
        if !depth_fits || samples == 0 || samples > 255 {
            return Err(CodecError::Unsupported("TIFF sample depth"));
        }

        let model = match colors {
            Colors::WhiteIsZero | Colors::BlackIsZero => SampleModel::Gray,
            Colors::Rgb | Colors::YCbCr => SampleModel::Rgb,
            Colors::Palette => {
                if bits > 8 {
                    return Err(CodecError::Unsupported(
                        "TIFF palette of more than 256 colors",
                    ));
                }
                SampleModel::Indexed {
                    palette: directory.palette(bits).into(),
                }
            }
            // `InkSet` 1 is CMYK.
            Colors::Separated if samples >= 4 && small(tag::INK_SET, 1) == 1 => SampleModel::Cmyk,
            Colors::Separated => SampleModel::Other(samples as u8),
            Colors::CieLab | Colors::IccLab | Colors::ItuLab if samples < 3 => SampleModel::Gray,
            Colors::CieLab | Colors::IccLab | Colors::ItuLab => SampleModel::Lab,
        };
        if samples < model.components() {
            return Err(CodecError::Corrupt("TIFF samples per pixel"));
        }
        let extra = directory.number(tag::EXTRA_SAMPLES);
        let alpha = match extra {
            _ if samples == model.components() || colors == Colors::Palette => AlphaMode::None,
            Some(1) => AlphaMode::Premultiplied,
            Some(2) => AlphaMode::Straight,
            _ => AlphaMode::None,
        };

        let mut reference = match colors {
            Colors::YCbCr => [0.0, 255.0, 128.0, 255.0, 128.0, 255.0],
            _ => [0.0; 6],
        };
        if let Some(values) = directory.fractions(tag::REFERENCE_BLACK_WHITE) {
            for (to, from) in reference.iter_mut().zip(values) {
                *to = from;
            }
        }
        let mut luma = [0.299, 0.587, 0.114];
        if let Some(values) = directory.fractions(tag::YCBCR_COEFFICIENTS) {
            for (to, from) in luma.iter_mut().zip(values) {
                *to = from;
            }
        }
        let subsampling = match directory.numbers(tag::YCBCR_SUBSAMPLING).as_deref() {
            Some(&[x @ (1 | 2 | 4), y @ (1 | 2 | 4)]) => (x as u32, y as u32),
            _ => (2, 2),
        };
        Ok(Self {
            file: directory.file,
            size,
            chunk,
            offsets,
            byte_counts,
            compression,
            bits,
            samples,
            planar,
            numbers,
            colors,
            predictor: small(tag::PREDICTOR, 1),
            reversed_bits: small(tag::FILL_ORDER, 1) == 2,
            fax_options: small(tag::T4_OPTIONS, 0),
            subsampling,
            luma,
            reference,
            jpeg_tables: directory.bytes(tag::JPEG_TABLES).unwrap_or_default(),
            jpeg_transform,
            model,
            alpha,
            dpi: directory.dpi(),
            orientation: match small(tag::ORIENTATION, 1) {
                value @ 1..=8 => value as u8,
                _ => 1,
            },
            icc: directory
                .bytes(tag::ICC_PROFILE)
                .filter(|icc| !icc.is_empty()),
        })
    }

    /// Bits per sample of the decoded image.
    fn depth(&self) -> u8 {
        let is_gray = matches!(self.colors, Colors::WhiteIsZero | Colors::BlackIsZero);
        match self.bits {
            1 if is_gray && self.alpha == AlphaMode::None => 1,
            ..=8 => 8,
            _ => 16,
        }
    }

    /// Samples per pixel in one strip or tile.
    fn chunk_samples(&self) -> usize {
        if self.planar { 1 } else { self.samples }
    }

    /// Decodes all strips or tiles, and returns the first problem met.
    fn decode_chunks(
        &self,
        directory: &Directory<'_>,
        limit: usize,
        image: &mut ImageData,
    ) -> Result<Option<CodecError>, CodecError> {
        let across = self.size.width.div_ceil(self.chunk.width) as usize;
        let down = self.size.height.div_ceil(self.chunk.height) as usize;
        let per_plane = across.saturating_mul(down);
        let is_tiled =
            self.chunk.width != self.size.width || directory.number(tag::TILE_WIDTH).is_some();
        let stride = packed_stride(self.chunk.width, self.chunk_samples(), self.bits as u8)?;
        checked_size(stride, self.chunk.height, limit)?;
        let planes = if self.planar {
            self.model.components() + usize::from(self.alpha != AlphaMode::None)
        } else {
            1
        };

        let mut error = None;
        let mut any = false;
        for index in 0..per_plane {
            if index >= self.offsets.len() {
                error = error.or(Some(SHORT));
                break;
            }
            let corner = (
                (index % across) as u32 * self.chunk.width,
                (index / across) as u32 * self.chunk.height,
            );
            let mut size = self.chunk;
            if !is_tiled {
                // The last strip is shorter. Tiles are always whole.
                size.height = size.height.min(self.size.height - corner.1);
            }
            let mut chunks = Vec::with_capacity(planes);
            for plane in 0..planes {
                let input = self.input(index + plane * per_plane);
                let (chunk, damage) =
                    match unpack::chunk(self, directory, input.unwrap_or_default(), size, limit) {
                        Ok(unpacked) => unpacked,
                        // Every other strip would fail the same way.
                        Err(damage @ (CodecError::Unsupported(_) | CodecError::LimitExceeded)) => {
                            return Err(damage);
                        }
                        Err(damage) => (Chunk::default(), Some(damage)),
                    };
                any |= !chunk.data.is_empty();
                error = error.or(damage);
                chunks.push(chunk);
            }
            self.place(&chunks, corner, size, image);
        }
        match error {
            Some(error) if !any => Err(error),
            error => Ok(error),
        }
    }

    /// The compressed data of a strip or tile.
    fn input(&self, index: usize) -> Option<&'a [u8]> {
        let start = usize::try_from(*self.offsets.get(index)?).ok()?;
        let rest = self.file.data.get(start..)?;
        let count = self
            .byte_counts
            .get(index)
            .and_then(|&count| usize::try_from(count).ok())
            .filter(|&count| count > 0)
            .unwrap_or(rest.len());
        Some(&rest[..count.min(rest.len())])
    }

    /// Converts the samples of a strip or tile and copies them into the image.
    ///
    /// `chunks` holds one chunk for each plane, or a single one with all samples.
    fn place(&self, chunks: &[Chunk], corner: (u32, u32), size: Size, image: &mut ImageData) {
        let columns = size.width.min(self.size.width.saturating_sub(corner.0)) as usize;
        let rows = size.height.min(self.size.height.saturating_sub(corner.1)) as usize;
        let samples_out = image.samples_per_pixel();
        let bits_out = usize::from(image.bits_per_component);
        let used = (columns * samples_out * bits_out).div_ceil(8);
        // Tiles are a multiple of 16 pixels wide, so this is a whole number of bytes.
        let start = corner.0 as usize * samples_out * bits_out / 8;
        let copies = chunks.len() == 1 && self.is_stored_as_is(&chunks[0], samples_out);

        let mut values = vec![0_u16; columns * samples_out];
        for y in 0..rows {
            let row_at = (corner.1 as usize + y) * image.stride + start;
            let Some(out) = image.data.get_mut(row_at..row_at + used) else {
                return;
            };
            if copies {
                let chunk = &chunks[0];
                let row = chunk.data.chunks(chunk.stride.max(1)).nth(y);
                for (to, &from) in out.iter_mut().zip(row.unwrap_or_default()) {
                    *to = from;
                }
                continue;
            }
            values.fill(0);
            for (plane, chunk) in chunks.iter().enumerate() {
                let end = ((y + 1) * chunk.stride).min(chunk.data.len());
                let row = chunk.data.get(y * chunk.stride..end).unwrap_or_default();
                // The raw samples of the row. Those past the colors and alpha are left out.
                for (i, raw) in samples(row, chunk.bits.max(1)).enumerate() {
                    let step = chunk.samples.max(1);
                    let (pixel, sample) = (i / step, i % step + plane);
                    if pixel >= columns {
                        break;
                    }
                    if sample < samples_out {
                        values[pixel * samples_out + sample] = self.widen(raw, chunk.bits, sample);
                    }
                }
            }
            if row_is_missing(chunks, y) {
                continue;
            }
            for pixel in values.chunks_exact_mut(samples_out) {
                self.convert(pixel);
            }
            store(&values, image.bits_per_component, self.colors, out);
        }
    }

    /// Whether the unpacked samples already have the layout of the finished image.
    fn is_stored_as_is(&self, chunk: &Chunk, samples_out: usize) -> bool {
        chunk.bits == u32::from(self.depth())
            && self.numbers == Numbers::Unsigned
            && chunk.samples == samples_out
            && matches!(
                self.colors,
                Colors::BlackIsZero
                    | Colors::Rgb
                    | Colors::Palette
                    | Colors::Separated
                    | Colors::IccLab
            )
    }

    /// Scales a raw sample to 16 bits. Palette indices stay as they are.
    fn widen(&self, raw: u32, bits: u32, sample: usize) -> u16 {
        if self.colors == Colors::Palette {
            return raw as u16;
        }
        // The a and b values of CIE Lab are signed whatever the sample format says.
        let signed = match self.colors {
            Colors::CieLab if sample < 3 => sample > 0,
            _ => self.numbers == Numbers::Signed,
        };
        match self.numbers {
            Numbers::Float => {
                let value = if bits == 16 {
                    half_to_f32(raw as u16)
                } else {
                    f32::from_bits(raw)
                };
                // Conversion to an integer clips, and turns NaN into 0.
                (value * 65_535.0 + 0.5) as u16
            }
            _ => {
                let raw = if signed { raw ^ 1 << (bits - 1) } else { raw };
                if bits > 16 {
                    (raw >> (bits - 16)) as u16
                } else {
                    let max = (1_u32 << bits) - 1;
                    (u64::from(raw) * 65_535 / u64::from(max)) as u16
                }
            }
        }
    }

    /// Converts the 16-bit samples of one pixel to the colors of the finished image.
    fn convert(&self, pixel: &mut [u16]) {
        match self.colors {
            Colors::WhiteIsZero => pixel[0] = !pixel[0],
            Colors::YCbCr => {
                let [y, cb, cr] = [0, 1, 2].map(|i| {
                    let black = self.reference[i * 2];
                    let white = self.reference[i * 2 + 1];
                    let range = if white == black { 1.0 } else { white - black };
                    let full = if i == 0 { 255.0 } else { 127.0 };
                    // The reference values are given for 8 bits here.
                    (f32::from(pixel[i]) / 257.0 - black) * full / range
                });
                let [red, green, blue] = self.luma;
                let r = y + cr * (2.0 - 2.0 * red);
                let b = y + cb * (2.0 - 2.0 * blue);
                let g = (y - red * r - blue * b) / if green == 0.0 { 1.0 } else { green };
                for (to, value) in pixel.iter_mut().zip([r, g, b]) {
                    *to = (value * 257.0 + 0.5) as u16;
                }
            }
            Colors::ItuLab => {
                // Ranges of ITU-T T.42: a from -85 to 85, b from -75 to 125.
                for (value, (low, range)) in
                    pixel[1..].iter_mut().zip([(-85.0, 170.0), (-75.0, 200.0)])
                {
                    let real = f32::from(*value) / 65_535.0 * range + low;
                    *value = ((real + 128.0) * 257.0 + 0.5) as u16;
                }
            }
            _ => {}
        }
    }
}

/// Whether no plane has data for row `y`. Such rows keep the zeros of the new image.
fn row_is_missing(chunks: &[Chunk], y: usize) -> bool {
    chunks
        .iter()
        .all(|chunk| y * chunk.stride >= chunk.data.len())
}

/// Writes 16-bit samples at the depth of the image.
fn store(values: &[u16], bits: u8, colors: Colors, out: &mut [u8]) {
    match bits {
        1 => {
            for (to, pixels) in out.iter_mut().zip(values.chunks(8)) {
                *to = pixels.iter().enumerate().fold(0, |byte, (i, &value)| {
                    byte | u8::from(value != 0) << (7 - i)
                });
            }
        }
        8 if colors == Colors::Palette => {
            for (to, &value) in out.iter_mut().zip(values) {
                *to = value as u8;
            }
        }
        8 => {
            for (to, &value) in out.iter_mut().zip(values) {
                *to = ((u32::from(value) + 128) / 257) as u8;
            }
        }
        _ => {
            for (to, value) in out.as_chunks_mut::<2>().0.iter_mut().zip(values) {
                to.copy_from_slice(&value.to_be_bytes());
            }
        }
    }
}

#[cfg(test)]
mod tests;
