//! Photoshop document decoder.
//!
//! Only the merged picture at the end of the file is read, not the layers. Spot colors are
//! printed onto it with the colors that the file gives for them, because the merged picture
//! leaves them out.

use std::ops::Range;
use std::sync::Arc;

use super::bytes::Endian;
use super::exif::Exif;
use super::{
    AlphaMode, DecodeOptions, DecodedImage, ImageData, ImageFormat, ImageInfo, Outcome,
    SampleModel, only_frame, packed_stride,
};
use crate::{CodecError, decode_packbits};

const BE: Endian = Endian::Big;
const SHORT: CodecError = CodecError::Corrupt("PSD data ends too soon");
const MAX_CHANNELS: usize = 56;

/// A channel for an extra ink.
#[derive(Debug, Clone, Copy)]
struct Spot {
    channel: usize,
    /// How much light the full ink lets through for each color of the image, up to 1.
    light: [f32; 4],
}

/// Everything before the pixels.
#[derive(Debug, Clone)]
struct Header<'a> {
    /// The large document format, with wider sizes.
    large: bool,
    channels: usize,
    width: u32,
    height: u32,
    depth: u8,
    model: SampleModel,
    /// Whether 0 is full ink in the file.
    inverted: bool,
    alpha: AlphaMode,
    /// The palette entry that is transparent.
    clear_index: Option<u8>,
    /// RGB entries.
    palette: Vec<u8>,
    spots: Vec<Spot>,
    dpi: Option<(f32, f32)>,
    icc: Option<&'a [u8]>,
    exif: Exif,
    /// Starts with the compression code.
    pixels: &'a [u8],
}

pub(super) fn info(data: &[u8]) -> Result<ImageInfo, CodecError> {
    let header = Header::read(data)?;
    Ok(ImageInfo {
        format: ImageFormat::Psd,
        width: header.width,
        height: header.height,
        frames: 1,
        bits_per_component: header.depth,
        model: header.model,
        dpi: header.dpi,
    })
}

pub(super) fn decode(data: &[u8], options: &DecodeOptions) -> Outcome {
    only_frame(options)?;
    let header = Header::read(data)?;
    let mut image = ImageData::new(
        header.width,
        header.height,
        header.depth,
        header.model.clone(),
        header.alpha,
        options.limit,
    )?;
    let channels = Channels::new(&header)?;
    let error = header.fill(&channels, &mut image).err();
    image.dpi = header.dpi;
    header.exif.apply(&mut image);
    image.icc = header.icc.map(<[u8]>::to_vec);
    Ok(DecodedImage { image, error })
}

/// Splits off a section that starts with its size. Sections that are cut short end early.
fn section<'a>(rest: &mut &'a [u8], wide: bool) -> Option<&'a [u8]> {
    let (size, prefix) = if wide {
        (BE.u64(rest, 0)?, 8)
    } else {
        (u64::from(BE.u32(rest, 0)?), 4)
    };
    let body = &rest[prefix..];
    let size = usize::try_from(size).ok()?.min(body.len());
    let (section, after) = body.split_at(size);
    *rest = after;
    Some(section)
}

impl<'a> Header<'a> {
    fn read(data: &'a [u8]) -> Result<Self, CodecError> {
        let version = BE.u16(data, 4).ok_or(SHORT)?;
        if !data.starts_with(b"8BPS") || !matches!(version, 1 | 2) {
            return Err(CodecError::Corrupt("PSD signature"));
        }
        let large = version == 2;
        let channels = usize::from(BE.u16(data, 12).ok_or(SHORT)?);
        let height = BE.u32(data, 14).ok_or(SHORT)?;
        let width = BE.u32(data, 18).ok_or(SHORT)?;
        let depth = BE.u16(data, 22).ok_or(SHORT)?;
        let mode = BE.u16(data, 24).ok_or(SHORT)?;
        if channels == 0 || channels > MAX_CHANNELS {
            return Err(CodecError::Corrupt("PSD channels"));
        }
        let mut rest = data.get(26..).ok_or(SHORT)?;
        let colors = section(&mut rest, false).ok_or(SHORT)?;
        let resources = section(&mut rest, false).ok_or(SHORT)?;
        let layers = section(&mut rest, large).ok_or(SHORT)?;

        let mut header = Self {
            large,
            channels,
            width,
            height,
            depth: match depth {
                1 | 8 | 16 => depth as u8,
                _ => return Err(CodecError::Unsupported("PSD sample depth")),
            },
            model: SampleModel::Gray,
            inverted: false,
            alpha: AlphaMode::None,
            clear_index: None,
            palette: Vec::new(),
            spots: Vec::new(),
            dpi: None,
            icc: None,
            exif: Exif::default(),
            pixels: rest,
        };
        match (mode, channels) {
            (0 | 1 | 8, _) | (7, 1) => {}
            (2, _) if depth == 8 => {
                // The table holds all reds, then all greens, then all blues.
                let entries = colors.len() / 3;
                header.palette = (0..entries.min(256))
                    .flat_map(|i| [colors[i], colors[i + entries], colors[i + entries * 2]])
                    .collect();
                header.model = SampleModel::Indexed {
                    palette: Arc::from(header.palette.as_slice()),
                };
            }
            (3, 3..) | (7, 3) => header.model = SampleModel::Rgb,
            (4, 4..) | (7, 4) => {
                header.model = SampleModel::Cmyk;
                header.inverted = true;
            }
            (9, 3..) => header.model = SampleModel::Lab,
            (7, _) => {
                header.model = SampleModel::Other(channels as u8);
                header.inverted = true;
            }
            _ => return Err(CodecError::Unsupported("PSD color mode")),
        }
        if (depth == 1) != (mode == 0) {
            return Err(CodecError::Corrupt("PSD sample depth"));
        }

        let color_channels = header.model.components();
        let mut extra = color_channels..channels;
        // A negative number of layers says that the first extra channel is the transparency of
        // the merged picture. It follows the size of the layer information.
        let layer_count = BE.u16(layers, if large { 8 } else { 4 });
        if depth > 1 && !extra.is_empty() && layer_count.is_some_and(|count| count >= 0x8000) {
            header.alpha = AlphaMode::Straight;
            extra.start += 1;
        }
        header.read_resources(resources, extra);
        if header.clear_index.is_some() {
            header.model = SampleModel::Rgb;
            header.alpha = AlphaMode::Straight;
        }
        Ok(header)
    }

    fn read_resources(&mut self, resources: &'a [u8], extra: Range<usize>) {
        let mut at = 0;
        while resources.get(at..at + 4) == Some(b"8BIM") {
            let Some(id) = BE.u16(resources, at + 4) else {
                break;
            };
            // A name with its length in front, padded to an even size.
            let name = usize::from(resources.get(at + 6).copied().unwrap_or(0));
            let size_at = at + 6 + (name + 1).next_multiple_of(2);
            let mut rest = resources.get(size_at..).unwrap_or_default();
            let Some(body) = section(&mut rest, false) else {
                break;
            };
            match id {
                0x03ed => {
                    // 16.16 fixed point, always per inch.
                    let read = |at| Some(BE.u32(body, at)? as f32 / 65_536.0);
                    if let (Some(x), Some(y)) = (read(0), read(8)) {
                        self.dpi = (x > 0.0 && y > 0.0).then_some((x, y));
                    }
                }
                0x03ef => self.read_spots(body, 14, extra.clone()),
                0x0435 => self.read_spots(body.get(4..).unwrap_or_default(), 13, extra.clone()),
                0x040f if !body.is_empty() => self.icc = Some(body),
                0x0417 if matches!(self.model, SampleModel::Indexed { .. }) => {
                    self.clear_index = BE.u16(body, 0).and_then(|index| u8::try_from(index).ok());
                }
                0x0422 => self.exif = Exif::parse(body),
                _ => {}
            }
            at = size_at + 4 + body.len().next_multiple_of(2);
        }
    }

    /// Reads `DisplayInfo`, which has one entry of `size` bytes for each extra channel.
    fn read_spots(&mut self, body: &[u8], size: usize, extra: Range<usize>) {
        self.spots.clear();
        // The transparency of the merged picture has no entry of its own.
        for (channel, entry) in extra.zip(body.chunks_exact(size)) {
            const SPOT: u8 = 2;
            if entry[12] != SPOT {
                continue;
            }
            let color = [2, 4, 6, 8]
                .map(|at| f32::from(u16::from_be_bytes([entry[at], entry[at + 1]])) / 65_535.0);
            let space = u16::from_be_bytes([entry[0], entry[1]]);
            let light = match (space, &self.model) {
                (0, SampleModel::Rgb) => color,
                (0, SampleModel::Gray) => {
                    [0.299 * color[0] + 0.587 * color[1] + 0.114 * color[2]; 4]
                }
                (0, SampleModel::Cmyk) => [color[0], color[1], color[2], 1.0],
                // CMYK colors are stored like the channels, with 1 for no ink.
                (2, SampleModel::Cmyk) => color,
                (2, SampleModel::Rgb) => [
                    color[0] * color[3],
                    color[1] * color[3],
                    color[2] * color[3],
                    1.0,
                ],
                // shortcut: spot colors given in Lab, HSB or by name in a book are left out,
                // convert them when such files turn up
                _ => continue,
            };
            self.spots.push(Spot { channel, light });
        }
    }

    /// Reads the pixels, stopping at the first row that is missing.
    fn fill(&self, channels: &Channels<'_>, image: &mut ImageData) -> Result<(), CodecError> {
        let stride = image.stride;
        let samples = image.samples_per_pixel();
        let max = if self.depth == 16 { 65_535 } else { 255 };
        let mut result = Ok(());
        let mut row = Vec::new();
        for (y, out) in image.data.chunks_exact_mut(stride).enumerate() {
            if self.depth == 1 {
                channels.read(0, y, &mut row)?;
                for (to, &from) in out.iter_mut().zip(&row) {
                    *to = !from;
                }
                continue;
            }
            if let Some(clear) = self.clear_index {
                channels.read(0, y, &mut row)?;
                for (to, &index) in out.as_chunks_mut::<4>().0.iter_mut().zip(&row) {
                    let at = usize::from(index) * 3;
                    if let Some(rgb) = self.palette.get(at..at + 3) {
                        to[..3].copy_from_slice(rgb);
                    }
                    to[3] = if index == clear { 0 } else { 255 };
                }
                continue;
            }
            for channel in 0..samples {
                // The channels before a missing one are still worth showing.
                let read = channels.read(channel, y, &mut row);
                if read.is_err() {
                    result = read;
                }
                let bytes = usize::from(self.depth / 8);
                for (to, from) in out
                    .chunks_exact_mut(samples * bytes)
                    .zip(row.chunks_exact(bytes))
                {
                    to[channel * bytes..][..bytes].copy_from_slice(from);
                }
            }
            if self.alpha != AlphaMode::None {
                // Clear pixels get 0 in the image, which is the largest value where 0 is ink.
                let clear = if self.inverted { max } else { 0 };
                self.for_each_pixel(out, |pixel| remove_white(pixel, max, clear));
            }
            for spot in &self.spots {
                let _ = channels.read(spot.channel, y, &mut row);
                let ink = row.clone();
                let mut ink = ink.chunks_exact(usize::from(self.depth / 8));
                self.for_each_pixel(out, |pixel| {
                    let amount = ink.next().map_or(0, |bytes| {
                        max - bytes.iter().fold(0, |n, &byte| n << 8 | u32::from(byte))
                    });
                    let amount = amount as f32 / max as f32;
                    for (value, light) in pixel.iter_mut().zip(spot.light) {
                        *value = (*value as f32 * (1.0 - amount * (1.0 - light)) + 0.5) as u32;
                    }
                });
            }
            if self.inverted {
                let colors = self.model.components();
                self.for_each_pixel(out, |pixel| {
                    for value in &mut pixel[..colors] {
                        *value = max - *value;
                    }
                });
            }
        }
        result
    }

    /// Runs `change` on the samples of each pixel, colors first and then alpha.
    fn for_each_pixel(&self, row: &mut [u8], mut change: impl FnMut(&mut [u32])) {
        let samples = self.model.components() + usize::from(self.alpha != AlphaMode::None);
        let bytes = usize::from(self.depth / 8);
        let mut pixel = [0; MAX_CHANNELS + 1];
        let pixel = &mut pixel[..samples];
        for out in row.chunks_exact_mut(samples * bytes) {
            for (value, from) in pixel.iter_mut().zip(out.chunks_exact(bytes)) {
                *value = from.iter().fold(0, |n, &byte| n << 8 | u32::from(byte));
            }
            change(pixel);
            for (value, to) in pixel.iter().zip(out.chunks_exact_mut(bytes)) {
                to.copy_from_slice(&value.to_be_bytes()[4 - bytes..]);
            }
        }
    }
}

/// Takes out the white that Photoshop blends into transparent pixels of the merged picture.
fn remove_white(pixel: &mut [u32], max: u32, clear: u32) {
    let Some((&mut alpha, colors)) = pixel.split_last_mut() else {
        return;
    };
    for color in colors {
        let value = color.saturating_sub(max - alpha);
        *color = (value * max + alpha / 2)
            .checked_div(alpha)
            .map_or(clear, |value| value.min(max));
    }
}

/// Finds rows of channels in the pixel data.
struct Channels<'a> {
    data: &'a [u8],
    height: usize,
    /// Bytes per unpacked row.
    stride: usize,
    /// Start of every row and the end of the last, if the rows are packed.
    packed: Option<Vec<usize>>,
}

impl<'a> Channels<'a> {
    fn new(header: &Header<'a>) -> Result<Self, CodecError> {
        let stride = packed_stride(header.width, 1, header.depth)?;
        let height = header.height as usize;
        let data = header.pixels.get(2..).ok_or(SHORT)?;
        let packed = match BE.u16(header.pixels, 0) {
            Some(0) => None,
            Some(1) => {
                let rows = height
                    .checked_mul(header.channels)
                    .ok_or(CodecError::LimitExceeded)?;
                let size = if header.large { 4 } else { 2 };
                let mut at = rows.checked_mul(size).ok_or(CodecError::LimitExceeded)?;
                // The table is part of the data, which bounds the number of rows kept.
                let table = data.get(..at).ok_or(SHORT)?;
                let mut starts = Vec::with_capacity(rows + 1);
                starts.push(at);
                for entry in table.chunks_exact(size) {
                    let count = entry
                        .iter()
                        .fold(0, |n: usize, &byte| n << 8 | usize::from(byte));
                    at = at.saturating_add(count);
                    starts.push(at);
                }
                Some(starts)
            }
            _ => return Err(CodecError::Unsupported("PSD compression")),
        };
        Ok(Self {
            data,
            height,
            stride,
            packed,
        })
    }

    /// Unpacks a row of a channel. What is missing becomes 0.
    fn read(&self, channel: usize, y: usize, row: &mut Vec<u8>) -> Result<(), CodecError> {
        row.clear();
        let index = channel * self.height + y;
        let mut complete = false;
        if let Some(starts) = &self.packed {
            if let Some(&[start, end]) = starts.get(index..index + 2) {
                let end = end.min(self.data.len());
                let packed = self.data.get(start..end).unwrap_or_default();
                *row = decode_packbits(packed, self.stride).data;
                complete = row.len() == self.stride;
            }
        } else if let Some(start) = index.checked_mul(self.stride) {
            let rest = self.data.get(start..).unwrap_or_default();
            row.extend_from_slice(&rest[..rest.len().min(self.stride)]);
            complete = row.len() == self.stride;
        }
        row.resize(self.stride, 0);
        if complete { Ok(()) } else { Err(SHORT) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::decode_image;

    fn file(
        size: (u32, u32),
        channels: u16,
        (depth, mode): (u16, u16),
        sections: [&[u8]; 3],
        pixels: &[u8],
    ) -> Vec<u8> {
        let mut out = b"8BPS\0\x01\0\0\0\0\0\0".to_vec();
        out.extend(channels.to_be_bytes());
        out.extend(size.1.to_be_bytes());
        out.extend(size.0.to_be_bytes());
        out.extend(depth.to_be_bytes());
        out.extend(mode.to_be_bytes());
        for section in sections {
            out.extend((section.len() as u32).to_be_bytes());
            out.extend(section);
        }
        out.extend(pixels);
        out
    }

    fn resource(id: u16, body: &[u8]) -> Vec<u8> {
        let mut out = b"8BIM".to_vec();
        out.extend(id.to_be_bytes());
        out.extend([0, 0]);
        out.extend((body.len() as u32).to_be_bytes());
        out.extend(body);
        out.resize(out.len().next_multiple_of(2), 0);
        out
    }

    fn read(file: &[u8]) -> ImageData {
        decode_image(file, &DecodeOptions::default()).unwrap()
    }

    #[test]
    fn planes_are_interleaved() {
        let raw = [0, 0, 1, 2, 3, 4, 5, 6];
        let rgb = read(&file((2, 1), 3, (8, 3), [&[]; 3], &raw));
        assert_eq!(rgb.data, [1, 3, 5, 2, 4, 6]);
        // Each row is a run of two.
        let packed = [0, 1, 0, 2, 0, 2, 0, 2, 255, 9, 255, 8, 255, 7];
        let rgb = read(&file((2, 1), 3, (8, 3), [&[]; 3], &packed));
        assert_eq!(rgb.data, [9, 8, 7, 9, 8, 7]);
    }

    #[test]
    fn inks_are_turned_over() {
        let cmyk = read(&file(
            (1, 1),
            4,
            (8, 4),
            [&[]; 3],
            &[0, 0, 255, 0, 200, 254],
        ));
        assert_eq!(cmyk.model, SampleModel::Cmyk);
        assert_eq!(cmyk.data, [0, 255, 55, 1]);
    }

    #[test]
    fn bitmaps_keep_one_bit() {
        let image = read(&file((3, 1), 1, (1, 0), [&[]; 3], &[0, 0, 0b1010_0000]));
        assert_eq!(image.bits_per_component, 1);
        assert_eq!(image.data, [0b0101_1111]);
    }

    #[test]
    fn transparency_loses_its_white() {
        // Layer information of 2 bytes with -1 layers.
        let layers = [0, 0, 0, 2, 0xff, 0xff];
        let pixels = [0, 0, 0xff, 0xff, 0, 0, 0x80, 0x00];
        let image = read(&file((1, 1), 2, (16, 1), [&[], &[], &layers], &pixels[..6]));
        assert_eq!(image.data, [0, 0, 0, 0]);
        let mut half = pixels;
        // Black at half strength over white.
        half[2..].copy_from_slice(&[0x7f, 0xff, 0x80, 0x00, 0, 0]);
        let image = read(&file((1, 1), 2, (16, 1), [&[], &[], &layers], &half));
        assert_eq!(image.data, [0, 0, 0x80, 0]);
    }

    #[test]
    fn a_spot_color_is_printed_on_the_picture() {
        // A spot color that keeps red light only.
        let mut info = vec![0, 0, 0xff, 0xff, 0, 0, 0, 0, 0, 0, 0, 100, 2, 0];
        let resources = resource(0x03ef, &info);
        // Full ink on the first pixel, none on the second.
        let pixels = [0, 0, 200, 200, 100, 100, 50, 50, 0, 255];
        let image = read(&file((2, 1), 4, (8, 3), [&[], &resources, &[]], &pixels));
        assert_eq!(image.data, [200, 0, 0, 200, 100, 50]);
        // A saved selection is not a color.
        info[12] = 0;
        let resources = resource(0x03ef, &info);
        let image = read(&file((2, 1), 4, (8, 3), [&[], &resources, &[]], &pixels));
        assert_eq!(image.data, [200, 100, 50, 200, 100, 50]);
    }

    #[test]
    fn resources_are_read() {
        let mut resources = resource(0x03ed, &[0, 150, 0, 0, 0, 1, 0, 1, 0, 75, 0, 0, 0, 1, 0, 1]);
        resources.extend(resource(0x040f, b"icc"));
        resources.extend(resource(0x0417, &[0, 1]));
        let palette = [1, 2, 3, 4, 5, 6];
        let image = read(&file(
            (2, 1),
            1,
            (8, 2),
            [&palette, &resources, &[]],
            &[0, 0, 0, 1],
        ));
        assert_eq!(image.dpi, Some((150.0, 75.0)));
        assert_eq!(image.icc.as_deref(), Some(&b"icc"[..]));
        assert_eq!(image.data, [1, 3, 5, 255, 2, 4, 6, 0]);
    }

    #[test]
    fn damaged_files_do_not_panic() {
        let layers = [0, 0, 0, 2, 0xff, 0xff];
        let resources = resource(0x03ef, &[0; 14]);
        let good = file(
            (2, 2),
            5,
            (8, 3),
            [&[], &resources, &layers],
            &[0, 0, 1, 2, 3],
        );
        assert!(
            decode(&good, &DecodeOptions::default())
                .unwrap()
                .error
                .is_some()
        );
        for at in 0..good.len() {
            let _ = decode(&good[..at], &DecodeOptions::default());
            let mut bad = good.clone();
            bad[at] = 0xff;
            let options = DecodeOptions {
                limit: 1 << 16,
                ..DecodeOptions::default()
            };
            let _ = decode(&bad, &options);
        }
    }
}
