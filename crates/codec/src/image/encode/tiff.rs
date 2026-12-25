//! TIFF encoder.

use super::{AlphaUse, MISSING_ROWS, Shape, check};
use crate::image::{AlphaMode, ImageData, SampleModel};
use crate::{CodecError, encode_ccitt_g4, encode_flate};

/// Bytes of samples to aim for in each strip. Smaller strips open faster, larger ones pack better.
const STRIP_BYTES: usize = 1 << 18;

/// Encodes a TIFF file.
///
/// One-bit images are packed with Group 4 fax coding, all others with Deflate. Every color model
/// is stored as it is, with alpha, ICC profile, resolution and orientation.
///
/// # Errors
///
/// Fails if rows are missing, or if the file would be over 4 GiB.
pub fn tiff(image: &ImageData) -> Result<Vec<u8>, CodecError> {
    check(image)?;
    let mut file = File {
        data: b"II\x2a\0\0\0\0\0".to_vec(),
        entries: Vec::new(),
    };
    if image.bits_per_component == 1 {
        file.fax(image)?;
    } else {
        file.deflate(image)?;
    }
    file.long(256, &[image.width]);
    file.long(257, &[image.height]);
    file.short(274, &[u16::from(image.orientation.clamp(1, 8))]);
    if let Some((x, y)) = image.dpi {
        for (tag, dpi) in [(282, x), (283, y)] {
            // Float to integer conversion clamps.
            let fraction = [(dpi * 1000.0).round() as u32, 1000];
            file.entry(tag, 5, 1, &fraction.map(u32::to_le_bytes).concat());
        }
        // Per inch.
        file.short(296, &[2]);
    }
    if let Some(icc) = image.icc.as_ref().filter(|icc| !icc.is_empty()) {
        file.entry(34_675, 7, icc.len(), icc);
    }
    file.finish()
}

struct File {
    data: Vec<u8>,
    /// Tag, type, count and either the value or its offset.
    entries: Vec<(u16, u16, u32, [u8; 4])>,
}

impl File {
    fn fax(&mut self, image: &ImageData) -> Result<(), CodecError> {
        let mut bits = Vec::new();
        for y in 0..image.height {
            // Fax coding wants 1 for black.
            let row = image.row(y).ok_or(MISSING_ROWS)?;
            bits.extend(row.iter().map(|byte| !byte));
        }
        let strip = encode_ccitt_g4(&bits, image.width, image.height)?;
        let (offset, size) = (self.position()?, strip.len());
        self.data.extend(strip);
        self.position()?;
        self.short(258, &[1]);
        self.short(259, &[4]);
        self.short(262, &[0]);
        self.long(273, &[offset]);
        self.long(279, &[size as u32]);
        Ok(())
    }

    fn deflate(&mut self, image: &ImageData) -> Result<(), CodecError> {
        // Palette numbers go in as they are, because differences between them mean nothing.
        let palette = match &image.model {
            SampleModel::Indexed { palette } if image.alpha == AlphaMode::None => Some(palette),
            _ => None,
        };
        let alpha = match image.model {
            // Alpha beside any number of inks is easily taken for one more ink.
            SampleModel::Other(_) => AlphaUse::OverWhite,
            _ => AlphaUse::Straight,
        };
        let mut shape = Shape::new(image, alpha);
        let bits = shape.bits();
        let samples = if palette.is_some() {
            1
        } else {
            shape.samples()
        };
        let row_bytes = image.width as usize * samples * usize::from(bits / 8);
        let rows = u32::try_from((STRIP_BYTES / row_bytes.max(1)).max(1))
            .unwrap_or(u32::MAX)
            .min(image.height);

        let (mut offsets, mut sizes) = (Vec::new(), Vec::new());
        let mut strip = Vec::new();
        for start in (0..image.height).step_by(rows as usize) {
            strip.clear();
            for y in start..image.height.min(start.saturating_add(rows)) {
                let row = image.row(y).ok_or(MISSING_ROWS)?;
                if palette.is_some() {
                    strip.extend(row);
                } else {
                    push_differences(&mut strip, shape.row(row), samples, bits);
                }
            }
            let packed = encode_flate(&strip, 6);
            offsets.push(self.position()?);
            sizes.push(packed.len() as u32);
            self.data.extend(packed);
        }
        self.position()?;

        self.short(258, &vec![u16::from(bits); samples]);
        self.short(259, &[8]);
        self.long(273, &offsets);
        self.short(277, &[samples as u16]);
        self.long(278, &[rows]);
        self.long(279, &sizes);
        let photometric = if let Some(palette) = palette {
            // All reds, then all greens, then all blues, in 16 bits.
            let map: Vec<u16> = (0..3)
                .flat_map(|color| (0..256).map(move |i| i * 3 + color))
                .map(|at| u16::from(palette.get(at).copied().unwrap_or(0)) * 257)
                .collect();
            self.short(320, &map);
            3
        } else {
            self.short(317, &[2]);
            match shape.model() {
                SampleModel::Gray => 1,
                SampleModel::Cmyk => 5,
                SampleModel::Lab => 9,
                SampleModel::Other(inks) => {
                    // Not CMYK, and this many.
                    self.short(332, &[2]);
                    self.short(334, &[u16::from(inks)]);
                    5
                }
                _ => 2,
            }
        };
        self.short(262, &[photometric]);
        if shape.has_alpha() && palette.is_none() {
            self.short(338, &[2]);
        }
        Ok(())
    }

    /// The offset of what comes next.
    fn position(&self) -> Result<u32, CodecError> {
        u32::try_from(self.data.len()).map_err(|_| CodecError::Unsupported("TIFF file size"))
    }

    fn short(&mut self, tag: u16, values: &[u16]) {
        let bytes: Vec<u8> = values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        self.entry(tag, 3, values.len(), &bytes);
    }

    fn long(&mut self, tag: u16, values: &[u32]) {
        let bytes: Vec<u8> = values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        self.entry(tag, 4, values.len(), &bytes);
    }

    fn entry(&mut self, tag: u16, kind: u16, count: usize, bytes: &[u8]) {
        let mut value = [0; 4];
        if let Some(start) = value.get_mut(..bytes.len()) {
            start.copy_from_slice(bytes);
        } else {
            // `finish` checks that every offset fits.
            self.data.resize(self.data.len().next_multiple_of(2), 0);
            value = (self.data.len() as u32).to_le_bytes();
            self.data.extend(bytes);
        }
        self.entries.push((tag, kind, count as u32, value));
    }

    fn finish(mut self) -> Result<Vec<u8>, CodecError> {
        self.data.resize(self.data.len().next_multiple_of(2), 0);
        let directory = self.position()?;
        self.data[4..8].copy_from_slice(&directory.to_le_bytes());
        self.entries.sort_unstable();
        self.data.extend((self.entries.len() as u16).to_le_bytes());
        for (tag, kind, count, value) in &self.entries {
            self.data.extend(tag.to_le_bytes());
            self.data.extend(kind.to_le_bytes());
            self.data.extend(count.to_le_bytes());
            self.data.extend(value);
        }
        // No other page follows.
        self.data.extend([0; 4]);
        self.position()?;
        Ok(self.data)
    }
}

/// Adds a row as the differences between neighboring pixels, 16-bit ones little-endian.
fn push_differences(out: &mut Vec<u8>, row: &[u8], samples: usize, bits: u8) {
    if bits == 16 {
        let value = |i: usize| u16::from_be_bytes([row[i * 2], row[i * 2 + 1]]);
        for i in 0..row.len() / 2 {
            let left = if i < samples { 0 } else { value(i - samples) };
            out.extend(value(i).wrapping_sub(left).to_le_bytes());
        }
    } else {
        for (i, value) in row.iter().enumerate() {
            let left = if i < samples { 0 } else { row[i - samples] };
            out.push(value.wrapping_sub(left));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::tests::{picture, read};
    use super::*;

    #[test]
    fn every_layout_comes_back() {
        let palette = Arc::from(&[9; 768][..]);
        for (bits, model, alpha) in [
            (8, SampleModel::Gray, AlphaMode::Straight),
            (16, SampleModel::Gray, AlphaMode::None),
            (8, SampleModel::Rgb, AlphaMode::None),
            (16, SampleModel::Rgb, AlphaMode::Straight),
            (8, SampleModel::Cmyk, AlphaMode::None),
            (8, SampleModel::Lab, AlphaMode::None),
            (8, SampleModel::Other(6), AlphaMode::None),
            (8, SampleModel::Indexed { palette }, AlphaMode::None),
        ] {
            let mut image = picture(9, 4, bits, model, alpha);
            image.dpi = Some((300.0, 72.5));
            image.icc = Some(b"profile".to_vec());
            image.orientation = 6;
            assert_eq!(read(&tiff(&image).unwrap()), image);
        }
        let bits = picture(16, 4, 1, SampleModel::Gray, AlphaMode::None);
        assert_eq!(read(&tiff(&bits).unwrap()), bits);
    }

    #[test]
    fn a_large_image_has_several_strips() {
        let image = picture(300, 1000, 8, SampleModel::Rgb, AlphaMode::None);
        assert_eq!(read(&tiff(&image).unwrap()), image);
    }
}
