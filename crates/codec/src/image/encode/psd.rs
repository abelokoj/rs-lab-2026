//! Photoshop document encoder.
//!
//! The file holds the merged picture. An image with alpha also gets one layer, because that is
//! where the format keeps transparency: programs mix white into the merged picture.

use std::io::{self, Write};

use super::{AlphaUse, BandEncoder, Rows, Shape, refuse, white};
use crate::image::{AlphaMode, ImageData, SampleModel};
use crate::{CodecError, encode_packbits};

/// Largest side of the first version of the format, and of the second.
const LARGEST_SIDES: [u32; 2] = [30_000, 300_000];
const MAX_CHANNELS: usize = 56;

/// A channel with its rows packed.
#[derive(Debug, Default)]
struct Plane {
    /// Bytes of each row.
    counts: Vec<u32>,
    data: Vec<u8>,
}

impl Plane {
    fn push(&mut self, row: &[u8]) {
        let packed = encode_packbits(row);
        // A row has at most 600000 bytes before packing.
        self.counts.push(packed.len() as u32);
        self.data.extend(packed);
    }

    fn size(&self, large: bool) -> usize {
        self.counts.len() * if large { 4 } else { 2 } + self.data.len()
    }

    fn write_counts(&self, out: &mut impl Write, large: bool) -> io::Result<()> {
        self.counts
            .iter()
            .try_for_each(|&count| write_size(out, count as usize, if large { 4 } else { 2 }))
    }
}

pub(super) struct Encoder<W> {
    rows: Rows,
    /// `None` when rows hold one sample per pixel, or bits.
    shape: Option<Shape>,
    header: ImageData,
    /// The merged picture, colors first and then alpha.
    planes: Vec<Plane>,
    /// The colors of the layer, if there is alpha. Its alpha is the same as above.
    layer: Vec<Plane>,
    out: W,
}

impl<W: Write> Encoder<W> {
    pub(super) fn new(out: W, header: &ImageData) -> io::Result<Self> {
        let rows = Rows::new(header)?;
        if header.width.max(header.height) > LARGEST_SIDES[1] {
            return Err(refuse(CodecError::Unsupported("PSD size")));
        }
        let indexed = matches!(header.model, SampleModel::Indexed { .. });
        let plain = header.bits_per_component == 1 || indexed && header.alpha == AlphaMode::None;
        let shape = (!plain).then(|| {
            let alpha = match header.model {
                // White is not the largest value of every sample here, so leave no doubt.
                SampleModel::Lab | SampleModel::Other(_) => AlphaUse::OverWhite,
                _ => AlphaUse::Straight,
            };
            Shape::new(header, alpha)
        });
        let (channels, layers) = match &shape {
            Some(shape) if shape.has_alpha() => (shape.samples(), shape.samples() - 1),
            Some(shape) => (shape.samples(), 0),
            None => (1, 0),
        };
        if channels > MAX_CHANNELS {
            return Err(refuse(CodecError::Unsupported("PSD channels")));
        }
        let planes = |count: usize| (0..count).map(|_| Plane::default()).collect();
        Ok(Self {
            rows,
            header: ImageData {
                model: shape
                    .as_ref()
                    .map_or_else(|| header.model.clone(), Shape::model),
                data: Vec::new(),
                icc: header.icc.clone(),
                ..*header
            },
            shape,
            planes: planes(channels),
            layer: planes(layers),
            out,
        })
    }

    /// Whether 0 is full ink in the file.
    fn is_inverted(&self) -> bool {
        matches!(self.header.model, SampleModel::Cmyk | SampleModel::Other(_))
    }

    fn resources(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut add = |id: u16, body: &[u8]| {
            out.extend(b"8BIM");
            out.extend(id.to_be_bytes());
            // An empty name.
            out.extend([0, 0]);
            out.extend((body.len() as u32).to_be_bytes());
            out.extend(body);
            if body.len() % 2 != 0 {
                out.push(0);
            }
        };
        if let Some((x, y)) = self.header.dpi {
            // 16.16 fixed point, then units: pixels per inch, and inches.
            let mut body = Vec::new();
            for side in [x, y] {
                body.extend(((side * 65_536.0) as u32).to_be_bytes());
                body.extend([0, 1, 0, 1]);
            }
            add(0x03ed, &body);
        }
        if let Some(icc) = &self.header.icc {
            add(0x040f, icc);
        }
        out
    }

    /// The section with the one layer.
    fn write_layer(&mut self, large: bool) -> io::Result<()> {
        let wide = if large { 8 } else { 4 };
        let Some(alpha) = self.planes.last().filter(|_| !self.layer.is_empty()) else {
            return write_size(&mut self.out, 0, wide);
        };
        let channels = self.layer.len() + 1;
        // The number of layers, then the record of the layer. Negative means that the merged
        // picture has alpha.
        let mut record = (-1_i16).to_be_bytes().to_vec();
        for edge in [0, 0, self.header.height, self.header.width] {
            record.extend(edge.to_be_bytes());
        }
        record.extend((channels as u16).to_be_bytes());
        let planes = std::iter::once((-1_i16, alpha)).chain((0..).zip(&self.layer));
        for (id, plane) in planes.clone() {
            record.extend(id.to_be_bytes());
            write_size(&mut record, plane.size(large) + 2, wide)?;
        }
        // Normal blending, opaque, not clipped. Then an empty mask, no blending ranges, and an
        // empty name that is padded to four bytes.
        record.extend(b"8BIMnorm\xff\0\0\0");
        record.extend([0, 0, 0, 12]);
        record.extend([0; 12]);

        let data: usize = planes.clone().map(|(_, plane)| plane.size(large) + 2).sum();
        let info = record.len() + data;
        let padded = info.next_multiple_of(4);
        // The layer information with its size, then an empty mask section.
        write_size(&mut self.out, wide + padded + 4, wide)?;
        write_size(&mut self.out, padded, wide)?;
        self.out.write_all(&record)?;
        for (_, plane) in planes {
            self.out.write_all(&[0, 1])?;
            plane.write_counts(&mut self.out, large)?;
            self.out.write_all(&plane.data)?;
        }
        self.out.write_all(&[0; 3][..padded - info])?;
        self.out.write_all(&[0; 4])
    }
}

/// Writes a big-endian number of 2, 4 or 8 bytes.
fn write_size(out: &mut impl Write, size: usize, bytes: usize) -> io::Result<()> {
    let size = size as u64;
    if bytes < 8 && size >> (bytes * 8) != 0 {
        return Err(refuse(CodecError::Unsupported("PSD file size")));
    }
    out.write_all(&size.to_be_bytes()[8 - bytes..])
}

impl<W: Write> BandEncoder for Encoder<W> {
    fn write_rows(&mut self, rows: &[u8]) -> io::Result<()> {
        let inverted = self.is_inverted();
        let bits = self.header.bits_per_component;
        let mut line = Vec::new();
        for row in self.rows.split(rows)? {
            let Some(shape) = &mut self.shape else {
                line.clear();
                // In bitmaps 1 is black.
                let flip = if bits == 1 { 0xff } else { 0 };
                line.extend(row.iter().map(|byte| byte ^ flip));
                self.planes[0].push(&line);
                continue;
            };
            let row = shape.row(row);
            let bytes = usize::from(bits / 8);
            let samples = self.planes.len();
            let colors = if self.layer.is_empty() {
                samples
            } else {
                samples - 1
            };
            let sample = |pixel: &[u8], channel: usize| {
                pixel[channel * bytes..][..bytes]
                    .iter()
                    .fold(0, |value, &byte| value << 8 | u32::from(byte))
            };
            let max = (1_u32 << bits) - 1;
            for channel in 0..samples {
                let flip = if inverted && channel < colors { max } else { 0 };
                line.clear();
                for pixel in row.chunks_exact(samples * bytes) {
                    super::push(&mut line, sample(pixel, channel) ^ flip, bits);
                }
                if let Some(layer) = self.layer.get_mut(channel) {
                    layer.push(&line);
                    line.clear();
                    let paper = white(&self.header.model, channel, bits);
                    for pixel in row.chunks_exact(samples * bytes) {
                        let alpha = sample(pixel, colors);
                        // Each product is below 2^32.
                        let value = (sample(pixel, channel) * alpha + max / 2) / max
                            + (paper * (max - alpha) + max / 2) / max;
                        super::push(&mut line, value.min(max) ^ flip, bits);
                    }
                }
                self.planes[channel].push(&line);
            }
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> io::Result<()> {
        self.rows.finish()?;
        let ImageData {
            width,
            height,
            bits_per_component: bits,
            ..
        } = self.header;
        let large = width.max(height) > LARGEST_SIDES[0];
        let mode: u16 = match &self.header.model {
            SampleModel::Gray if bits == 1 => 0,
            SampleModel::Gray => 1,
            SampleModel::Indexed { .. } => 2,
            SampleModel::Rgb => 3,
            SampleModel::Cmyk => 4,
            SampleModel::Other(_) => 7,
            SampleModel::Lab => 9,
        };
        let mut head = b"8BPS\0".to_vec();
        head.push(if large { 2 } else { 1 });
        head.extend([0; 6]);
        head.extend((self.planes.len() as u16).to_be_bytes());
        head.extend(height.to_be_bytes());
        head.extend(width.to_be_bytes());
        head.extend([0, bits]);
        head.extend(mode.to_be_bytes());
        if let SampleModel::Indexed { palette } = &self.header.model {
            // 256 reds, then the greens, then the blues.
            head.extend(768_u32.to_be_bytes());
            for color in 0..3 {
                head.extend((0..256).map(|i| palette.get(i * 3 + color).copied().unwrap_or(0)));
            }
        } else {
            head.extend([0; 4]);
        }
        let resources = self.resources();
        write_size(&mut head, resources.len(), 4)?;
        head.extend(resources);
        self.out.write_all(&head)?;
        self.write_layer(large)?;

        self.out.write_all(&[0, 1])?;
        for plane in &self.planes {
            plane.write_counts(&mut self.out, large)?;
        }
        for plane in &self.planes {
            self.out.write_all(&plane.data)?;
        }
        self.out.flush()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::psd;
    use super::super::tests::{picture, read};
    use super::*;

    #[test]
    fn every_layout_comes_back() {
        let palette = Arc::from(&[9; 768][..]);
        for (bits, model) in [
            (8, SampleModel::Gray),
            (16, SampleModel::Rgb),
            (8, SampleModel::Cmyk),
            (16, SampleModel::Lab),
            (8, SampleModel::Other(6)),
            (8, SampleModel::Indexed { palette }),
        ] {
            let mut image = picture(9, 4, bits, model, AlphaMode::None);
            image.dpi = Some((150.0, 75.5));
            image.icc = Some(b"odd".to_vec());
            assert_eq!(read(&psd(&image).unwrap()), image);
        }
        let bits = picture(16, 4, 1, SampleModel::Gray, AlphaMode::None);
        assert_eq!(read(&psd(&bits).unwrap()), bits);
    }

    #[test]
    fn transparency_comes_back() {
        for bits in [8, 16] {
            for model in [SampleModel::Rgb, SampleModel::Cmyk] {
                let mut image = picture(3, 2, bits, model, AlphaMode::Straight);
                assert_eq!(read(&psd(&image).unwrap()), image);
                // Clear pixels have no color.
                image.data.fill(0);
                assert_eq!(read(&psd(&image).unwrap()).data, image.data);
            }
        }
    }

    #[test]
    fn a_very_wide_image_uses_the_large_format() {
        let image = picture(30_001, 1, 8, SampleModel::Gray, AlphaMode::None);
        let file = psd(&image).unwrap();
        assert_eq!(file[5], 2);
        assert_eq!(read(&file), image);
    }
}
