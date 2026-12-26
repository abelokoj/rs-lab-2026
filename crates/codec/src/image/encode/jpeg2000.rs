//! JPEG 2000 encoder (T.800), one quality layer in a JP2 file.

mod block;
mod packet;
mod wavelet;

#[cfg(test)]
pub(crate) use block::Block;
#[cfg(test)]
pub(crate) use packet::Packet;
#[cfg(test)]
pub(crate) use wavelet::Kind as SubBandKind;

use super::{AlphaUse, MISSING_ROWS, Shape, check};
use crate::CodecError;
use crate::image::{ImageData, SampleModel};
use block::Block;
use packet::Packet;
use wavelet::{Band, bands, irreversible, reversible};

/// Side of a tile. It is a multiple of the code-block side times 2^[`MAX_LEVELS`], so tiles can
/// be coded as if each started at 0, and one precinct holds each resolution of a tile.
const TILE: u32 = 4096;
const MAX_LEVELS: u32 = 5;
/// Bits that samples may gain in the transform beyond the gain of the filters, plus one.
const GUARD_BITS: u32 = 2;
/// Side of a code-block.
const BLOCK: usize = 64;

/// How much a JPEG 2000 file may differ from the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Jpeg2000Quality {
    /// Not at all.
    Lossless,
    /// By an amount that is hard to see at 80 and plain at 20. The range is 1 to 100.
    Lossy(u8),
}

/// Encodes a JP2 file: gray, RGB, CMYK or Lab, with alpha, resolution and ICC profile.
///
/// One-bit images are stored with 8 bits.
///
/// # Errors
///
/// Fails if the image has other colors, if rows are missing, or if the file would be over 4 GiB.
pub fn jpeg2000(image: &ImageData, quality: Jpeg2000Quality) -> Result<Vec<u8>, CodecError> {
    check(image)?;
    let mut shape = Shape::new(image, AlphaUse::Straight);
    if let SampleModel::Other(_) = shape.model() {
        return Err(CodecError::Unsupported("JPEG 2000 colors"));
    }
    let coding = Coding::new(image, &shape, quality);
    let mut out = file_header(image, &shape)?;
    // A length of 0 means up to the end of the file.
    out.extend(b"\0\0\0\0jp2c");
    coding.write_header(&mut out);

    let mut number = 0_u32;
    for top in (0..image.height).step_by(TILE as usize) {
        let rows = TILE.min(image.height - top) as usize;
        // The samples of all tiles beside each other.
        let mut samples = Vec::new();
        for y in top..top + rows as u32 {
            let row = shape.row(image.row(y).ok_or(MISSING_ROWS)?);
            if coding.bits == 16 {
                let (pairs, _) = row.as_chunks::<2>();
                samples.extend(pairs.iter().copied().map(u16::from_be_bytes));
            } else {
                samples.extend(row.iter().map(|&sample| u16::from(sample)));
            }
        }
        for left in (0..image.width).step_by(TILE as usize) {
            let columns = TILE.min(image.width - left) as usize;
            let planes = coding.planes(&samples, image.width as usize, left as usize, columns);
            let data = coding.tile(planes, columns, rows);
            // The marker segment and the start of data take 14 bytes.
            let size = u32::try_from(data.len() + 14)
                .map_err(|_| CodecError::Unsupported("JPEG 2000 tile size"))?;
            let number_16 = u16::try_from(number)
                .ok()
                .filter(|&number| number < u16::MAX)
                .ok_or(CodecError::Unsupported("JPEG 2000 image size"))?;
            out.extend(b"\xff\x90\0\x0a");
            out.extend(number_16.to_be_bytes());
            out.extend(size.to_be_bytes());
            // The first of one part, then the start of data.
            out.extend(b"\0\x01\xff\x93");
            out.extend(data);
            number += 1;
        }
    }
    out.extend(b"\xff\xd9");
    Ok(out)
}

/// The boxes before the codestream.
fn file_header(image: &ImageData, shape: &Shape) -> Result<Vec<u8>, CodecError> {
    let samples = shape.samples();
    let mut header = Vec::new();

    let mut body = image.height.to_be_bytes().to_vec();
    body.extend(image.width.to_be_bytes());
    body.extend((samples as u16).to_be_bytes());
    // Depth, the one kind of compression, known colors, no rights information.
    body.extend([shape.bits() - 1, 7, 0, 0]);
    push_box(&mut header, b"ihdr", &body)?;

    let icc = image.icc.as_ref().filter(|icc| !icc.is_empty());
    let body = if let Some(icc) = icc {
        let mut body = vec![2, 0, 0];
        body.extend(icc);
        body
    } else {
        let space: u32 = match shape.model() {
            SampleModel::Gray => 17,
            SampleModel::Cmyk => 12,
            SampleModel::Lab => 14,
            _ => 16,
        };
        let mut body = vec![1, 0, 0];
        body.extend(space.to_be_bytes());
        if space == 14 {
            // Range and offset of L, a and b as they are in the image, then D50 light.
            let half = 1_u32 << (shape.bits() - 1);
            for number in [100, 0, 255, half, 255, half, 0x0044_3530] {
                body.extend(number.to_be_bytes());
            }
        }
        body
    };
    push_box(&mut header, b"colr", &body)?;

    if shape.has_alpha() {
        let colors = samples as u16 - 1;
        let mut body = (colors + 1).to_be_bytes().to_vec();
        for color in 0..colors {
            // Color, and which one.
            for number in [color, 0, color + 1] {
                body.extend(number.to_be_bytes());
            }
        }
        // Opacity of the whole image.
        for number in [colors, 1, 0] {
            body.extend(number.to_be_bytes());
        }
        push_box(&mut header, b"cdef", &body)?;
    }

    if let Some((x, y)) = image.dpi {
        // Pixels per meter as a fraction and a power of ten, down before across.
        let parts = [y, x].map(|dpi| {
            let mut meter = f64::from(dpi) / 0.0254;
            let mut exponent = 0_i8;
            while meter > 6000.0 && exponent < 9 {
                meter /= 10.0;
                exponent += 1;
            }
            ((meter * 10.0).round() as u16, exponent)
        });
        let mut body = Vec::new();
        for (top, _) in parts {
            body.extend(top.to_be_bytes());
            body.extend(10_u16.to_be_bytes());
        }
        body.extend(parts.map(|(_, exponent)| exponent as u8));
        let mut capture = Vec::new();
        push_box(&mut capture, b"resc", &body)?;
        push_box(&mut header, b"res ", &capture)?;
    }

    let mut out = Vec::new();
    push_box(&mut out, b"jP  ", b"\r\n\x87\n")?;
    push_box(&mut out, b"ftyp", b"jp2 \0\0\0\0jp2 ")?;
    push_box(&mut out, b"jp2h", &header)?;
    Ok(out)
}

fn push_box(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) -> Result<(), CodecError> {
    let size = u32::try_from(body.len() + 8)
        .map_err(|_| CodecError::Unsupported("JPEG 2000 ICC profile size"))?;
    out.extend(size.to_be_bytes());
    out.extend(kind);
    out.extend(body);
    Ok(())
}

/// Settings that all tiles share.
#[derive(Debug)]
struct Coding {
    width: u32,
    height: u32,
    bits: u32,
    components: usize,
    /// Whether the first three components are red, green and blue, which are coded as luma and
    /// two color differences.
    mixes_colors: bool,
    levels: u32,
    /// Size of a quantization step for noise of one unit, or `None` for lossless coding.
    step: Option<f32>,
}

impl Coding {
    fn new(image: &ImageData, shape: &Shape, quality: Jpeg2000Quality) -> Self {
        let bits = u32::from(shape.bits());
        Self {
            width: image.width,
            height: image.height,
            bits,
            components: shape.samples(),
            mixes_colors: shape.model() == SampleModel::Rgb,
            levels: image.width.min(image.height).ilog2().min(MAX_LEVELS),
            step: match quality {
                Jpeg2000Quality::Lossless => None,
                Jpeg2000Quality::Lossy(quality) => {
                    // An eighth of a gray level at 100, twice as much every 12 steps down.
                    let halvings = f32::from(100 - quality.clamp(1, 100)) / 12.0;
                    Some(halvings.exp2() / 8.0 * 2_f32.powi(bits as i32 - 8))
                }
            },
        }
    }

    /// Exponent and mantissa of the quantization step of a subband (T.800, Annex E).
    ///
    /// A lossless file only gives the exponent, which tells the number of bit-planes.
    fn quantization(&self, band: &Band) -> (u32, u32) {
        let range = self.bits + band.kind.gain();
        let Some(step) = self.step else {
            // Color differences need one more bit.
            return (range + u32::from(self.mixes_colors), 0);
        };
        let step = step / band.weight();
        let floor = step.log2().floor();
        let mantissa = ((step / floor.exp2() - 1.0) * 2048.0)
            .round()
            .clamp(0.0, 2047.0);
        let exponent = (range as i32 - floor as i32).clamp(0, 31);
        (exponent as u32, mantissa as u32)
    }

    /// Bit-planes that a decoder expects in a subband.
    fn bit_planes(&self, band: &Band) -> u32 {
        GUARD_BITS + self.quantization(band).0 - 1
    }

    fn write_header(&self, out: &mut Vec<u8>) {
        // Start of codestream, then the size.
        out.extend(b"\xff\x4f\xff\x51");
        out.extend((38 + 3 * self.components as u16).to_be_bytes());
        out.extend([0, 0]);
        for number in [self.width, self.height, 0, 0, TILE, TILE, 0, 0] {
            out.extend(number.to_be_bytes());
        }
        out.extend((self.components as u16).to_be_bytes());
        for _ in 0..self.components {
            out.extend([self.bits as u8 - 1, 1, 1]);
        }

        // Coding style: layers, then resolutions, then components; one layer.
        out.extend(b"\xff\x52\0\x0c\0\0\0\x01");
        out.push(u8::from(self.mixes_colors));
        out.push(self.levels as u8);
        // The exponents of the code-block sides are stored less 2.
        let side = BLOCK.ilog2() as u8 - 2;
        out.extend([side, side, 0, u8::from(self.step.is_none())]);

        // Quantization.
        let mut steps = Vec::new();
        for band in bands(1, 1, self.levels).iter().flatten() {
            let (exponent, mantissa) = self.quantization(band);
            if self.step.is_some() {
                steps.extend(((exponent << 11 | mantissa) as u16).to_be_bytes());
            } else {
                steps.push((exponent << 3) as u8);
            }
        }
        out.extend(b"\xff\x5c");
        out.extend((steps.len() as u16 + 3).to_be_bytes());
        out.push((GUARD_BITS << 5) as u8 | if self.step.is_some() { 2 } else { 0 });
        out.extend(steps);
    }

    /// Splits a tile into components with 0 in the middle of their range.
    fn planes(&self, samples: &[u16], width: usize, left: usize, columns: usize) -> Vec<Vec<i32>> {
        let middle = 1 << (self.bits - 1);
        (0..self.components)
            .map(|component| {
                samples
                    .chunks_exact(width * self.components)
                    .flat_map(|row| {
                        row.chunks_exact(self.components)
                            .skip(left)
                            .take(columns)
                            .map(|pixel| i32::from(pixel[component]) - middle)
                    })
                    .collect()
            })
            .collect()
    }

    /// Codes a tile. The result is what follows the start-of-data marker.
    fn tile(&self, mut planes: Vec<Vec<i32>>, width: usize, height: usize) -> Vec<u8> {
        let resolutions = bands(width, height, self.levels);
        let mixes_whole = self.mixes_colors && self.step.is_none();
        if let Some([r, g, b]) = planes.first_chunk_mut::<3>().filter(|_| mixes_whole) {
            for ((r, g), b) in r.iter_mut().zip(g).zip(b) {
                let luma = (*r + 2 * *g + *b) >> 2;
                (*r, *g, *b) = (luma, *b - *g, *r - *g);
            }
        }
        let coded: Vec<Vec<i32>> = match self.step {
            None => {
                for plane in &mut planes {
                    reversible(plane, width, self.levels);
                }
                planes
            }
            Some(_) => self.quantized(&planes, width, &resolutions),
        };

        let mut out = Vec::new();
        for resolution in &resolutions {
            for plane in &coded {
                let mut packet = Packet::default();
                for band in resolution {
                    let (blocks, across) = code_blocks(plane, width, band, self.bit_planes(band));
                    packet.add(&blocks, across, self.bit_planes(band));
                }
                packet.write(&mut out);
            }
        }
        out
    }

    /// The lossy path from samples to quantized coefficients.
    fn quantized(
        &self,
        planes: &[Vec<i32>],
        width: usize,
        resolutions: &[Vec<Band>],
    ) -> Vec<Vec<i32>> {
        let mut planes: Vec<Vec<f32>> = planes
            .iter()
            .map(|plane| plane.iter().map(|&sample| sample as f32).collect())
            .collect();
        if let Some([r, g, b]) = planes.first_chunk_mut::<3>().filter(|_| self.mixes_colors) {
            for ((r, g), b) in r.iter_mut().zip(g).zip(b) {
                let [red, green, blue] = [*r, *g, *b];
                *r = 0.299 * red + 0.587 * green + 0.114 * blue;
                *g = -0.168_75 * red - 0.331_26 * green + 0.5 * blue;
                *b = 0.5 * red - 0.418_69 * green - 0.081_31 * blue;
            }
        }
        planes
            .into_iter()
            .map(|mut plane| {
                irreversible(&mut plane, width, self.levels);
                let mut coded = vec![0; plane.len()];
                for band in resolutions.iter().flatten() {
                    let (exponent, mantissa) = self.quantization(band);
                    let range = (self.bits + band.kind.gain()) as i32;
                    let step =
                        2_f32.powi(range - exponent as i32) * (1.0 + mantissa as f32 / 2048.0);
                    for y in band.rows.clone() {
                        let row = y * width + band.columns.start..y * width + band.columns.end;
                        for (to, from) in coded[row.clone()].iter_mut().zip(&plane[row]) {
                            // Float to integer conversion drops the fraction, as it should.
                            *to = (from / step) as i32;
                        }
                    }
                }
                coded
            })
            .collect()
    }
}

/// Codes the blocks of a subband. Also returns how many there are across.
fn code_blocks(plane: &[i32], width: usize, band: &Band, bit_planes: u32) -> (Vec<Block>, usize) {
    // The guard bits make sure that this changes nothing in ordinary pictures.
    let largest = (1_i32 << bit_planes.min(30)) - 1;
    let mut blocks = Vec::new();
    let mut samples = Vec::new();
    for top in band.rows.clone().step_by(BLOCK) {
        for left in band.columns.clone().step_by(BLOCK) {
            let right = band.columns.end.min(left + BLOCK);
            samples.clear();
            for y in top..band.rows.end.min(top + BLOCK) {
                let row = &plane[y * width + left..y * width + right];
                samples.extend(row.iter().map(|&sample| sample.clamp(-largest, largest)));
            }
            blocks.push(Block::code(&samples, right - left, band.kind));
        }
    }
    (blocks, band.columns.len().div_ceil(BLOCK))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{picture, read};
    use super::*;
    use crate::image::AlphaMode;

    #[test]
    fn lossless_files_come_back() {
        for (width, height) in [(1, 1), (3, 200), (64, 64), (130, 67)] {
            for model in [
                SampleModel::Gray,
                SampleModel::Rgb,
                SampleModel::Cmyk,
                SampleModel::Lab,
            ] {
                for alpha in [AlphaMode::None, AlphaMode::Straight] {
                    let image = picture(width, height, 8, model.clone(), alpha);
                    let back = read(&jpeg2000(&image, Jpeg2000Quality::Lossless).unwrap());
                    assert_eq!(back, image);
                }
            }
        }
    }

    #[test]
    fn deep_samples_round_trip_at_full_sixteen_bit_precision() {
        let image = picture(40, 30, 16, SampleModel::Rgb, AlphaMode::None);
        let back = read(&jpeg2000(&image, Jpeg2000Quality::Lossless).unwrap());
        assert_eq!(back.bits_per_component, 16);
        assert_eq!(back, image);
    }

    #[test]
    fn metadata_comes_back() {
        let mut image = picture(8, 8, 8, SampleModel::Rgb, AlphaMode::None);
        image.dpi = Some((600.0, 72.0));
        let mut profile = vec![0; 128];
        profile[16..20].copy_from_slice(b"RGB ");
        image.icc = Some(profile);
        let back = read(&jpeg2000(&image, Jpeg2000Quality::Lossless).unwrap());
        assert_eq!(back.icc, image.icc);
        let (x, y) = back.dpi.unwrap();
        assert!((x - 600.0).abs() < 0.2 && (y - 72.0).abs() < 0.2);
    }

    #[test]
    fn lower_quality_is_smaller_and_still_close() {
        let mut image = picture(200, 150, 8, SampleModel::Rgb, AlphaMode::None);
        for (i, value) in image.data.iter_mut().enumerate() {
            let (x, y) = (i / 3 % 200, i / 3 / 200);
            // Smooth, with an edge.
            *value = (x / 2 + y / 3 + i % 3 * 20 + if x > 90 { 60 } else { 0 }) as u8;
        }
        let mut last = usize::MAX;
        for (quality, largest) in [(100, 3), (70, 8), (30, 60)] {
            let file = jpeg2000(&image, Jpeg2000Quality::Lossy(quality)).unwrap();
            assert!(file.len() < last);
            last = file.len();
            let back = read(&file);
            let differences = back.data.iter().zip(&image.data);
            let worst = differences.map(|(a, b)| a.abs_diff(*b)).max();
            assert!(worst.unwrap() <= largest, "{worst:?} at {quality}");
        }
    }

    #[test]
    fn large_images_have_tiles() {
        let mut image = picture(4100, 3, 8, SampleModel::Gray, AlphaMode::None);
        image.data[4095..4099].copy_from_slice(&[0, 255, 0, 255]);
        let back = read(&jpeg2000(&image, Jpeg2000Quality::Lossless).unwrap());
        assert_eq!(back, image);
    }
}
