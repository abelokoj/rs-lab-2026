//! Windows and OS/2 bitmap decoder.

use std::sync::Arc;

use super::bytes::{Endian, linear_to_srgb, samples};
use super::{
    AlphaMode, DecodeOptions, DecodedImage, ImageData, ImageFormat, ImageInfo, Outcome,
    SampleModel, checked_size, jpeg, packed_stride, png,
};
use crate::{CcittParams, CodecError, Filter};

/// Most images looked for in an OS/2 bitmap array.
const MAX_FRAMES: usize = 4096;
const METERS_PER_INCH: f32 = 0.0254;
const LE: Endian = Endian::Little;
const SHORT: CodecError = CodecError::Corrupt("BMP header is cut short");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compression {
    None,
    Rle4,
    Rle8,
    /// Runs of BGR pixels, from OS/2.
    Rle24,
    /// CCITT Group 3, one-dimensional, from OS/2.
    Huffman,
    Jpeg,
    Png,
}

/// One color channel of a 16-bit or 32-bit pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Field {
    shift: u32,
    max: u32,
}

impl Field {
    fn new(mask: u32) -> Option<Self> {
        (mask != 0).then(|| Self {
            shift: mask.trailing_zeros(),
            max: mask >> mask.trailing_zeros(),
        })
    }

    fn read(self, pixel: u32) -> u8 {
        let value = u64::from(pixel >> self.shift & self.max);
        ((value * 255 + u64::from(self.max) / 2) / u64::from(self.max)) as u8
    }
}

/// What the headers of one bitmap say.
#[derive(Debug, Clone)]
struct Header<'a> {
    width: u32,
    height: u32,
    top_down: bool,
    bits: u32,
    compression: Compression,
    /// Red, green, blue and alpha.
    fields: [Option<Field>; 4],
    /// RGB entries.
    palette: Vec<u8>,
    pixels: &'a [u8],
    dpi: Option<(f32, f32)>,
    icc: Option<&'a [u8]>,
}

/// Whether the data starts like a bitmap file or a bitmap array.
pub(super) fn is_bmp(data: &[u8]) -> bool {
    match data.get(..2) {
        Some(b"BM") => LE
            .u32(data, 14)
            .is_some_and(|size| (12..=256).contains(&size)),
        Some(b"BA") => data.get(14..16) == Some(b"BM"),
        _ => false,
    }
}

pub(super) fn info(data: &[u8]) -> Result<ImageInfo, CodecError> {
    let starts = bitmaps(data);
    let header = Header::read(data, *starts.first().ok_or(SHORT)?)?;
    let mut info = match header.compression {
        Compression::Jpeg => jpeg::info(header.pixels)?,
        Compression::Png => png::info(header.pixels)?,
        _ => ImageInfo {
            format: ImageFormat::Bmp,
            width: header.width,
            height: header.height,
            frames: 1,
            bits_per_component: header.depth(),
            model: header.model(),
            dpi: None,
        },
    };
    info.format = ImageFormat::Bmp;
    info.frames = starts.len();
    info.dpi = header.dpi.or(info.dpi);
    Ok(info)
}

pub(super) fn decode(data: &[u8], options: &DecodeOptions) -> Outcome {
    let starts = bitmaps(data);
    let start = *starts
        .get(options.frame)
        .ok_or(CodecError::Corrupt("no such frame"))?;
    let header = Header::read(data, start)?;
    let mut decoded = if matches!(header.compression, Compression::Jpeg | Compression::Png) {
        // The caller shrinks the result, so the embedded image comes at its full size.
        let options = DecodeOptions {
            frame: 0,
            reduce: 0,
            ..*options
        };
        if header.compression == Compression::Jpeg {
            jpeg::decode(header.pixels, &options)?
        } else {
            png::decode(header.pixels, &options)?
        }
    } else {
        header.decode(options.limit)?
    };
    let image = &mut decoded.image;
    image.dpi = header.dpi.or(image.dpi);
    if let Some(icc) = header.icc {
        image.icc = Some(icc.to_vec());
    }
    Ok(decoded)
}

/// Where each bitmap file header starts.
fn bitmaps(data: &[u8]) -> Vec<usize> {
    if !data.starts_with(b"BA") {
        return vec![0];
    }
    let mut starts = Vec::new();
    let mut at = 0;
    while starts.len() < MAX_FRAMES && data.get(at..at + 2) == Some(b"BA") {
        if data.get(at + 14..at + 16) == Some(b"BM") {
            starts.push(at + 14);
        }
        match LE
            .u32(data, at + 6)
            .and_then(|next| usize::try_from(next).ok())
        {
            // Entries only point forward, so the chain ends.
            Some(next) if next > at && next < data.len() => at = next,
            _ => break,
        }
    }
    starts
}

impl<'a> Header<'a> {
    fn read(data: &'a [u8], file_at: usize) -> Result<Self, CodecError> {
        let at = file_at + 14;
        let short = |offset: usize| LE.u16(data, at + offset).map(u32::from);
        let long = |offset: usize| LE.u32(data, at + offset);
        let pixels_at = LE.u32(data, file_at + 10).ok_or(SHORT)? as usize;
        let size = long(0).ok_or(SHORT)? as usize;
        // Fields past the size of a short OS/2 2.x header count as 0.
        let field = |offset: usize| {
            if offset + 4 <= size {
                long(offset).ok_or(SHORT)
            } else {
                Ok(0)
            }
        };
        let mut masks = [0; 4];
        let mut compression = Compression::None;
        let mut dpi = None;
        let mut colors = 0;
        let mut entry_size = 4;
        let mut palette_at = at.checked_add(size).ok_or(SHORT)?;
        let (width, height, bits);
        if size == 12 {
            width = short(4).ok_or(SHORT)?;
            height = short(6).ok_or(SHORT)? as i32;
            bits = short(10).ok_or(SHORT)?;
            entry_size = 3;
        } else if (16..=256).contains(&size) {
            width = long(4).ok_or(SHORT)?;
            height = long(8).ok_or(SHORT)? as i32;
            bits = short(14).ok_or(SHORT)?;
            let is_os2 = size == 64 || size < 40;
            let kind = field(16)?;
            compression = match kind {
                0 => Compression::None,
                1 => Compression::Rle8,
                2 => Compression::Rle4,
                3 if is_os2 => Compression::Huffman,
                4 if is_os2 => Compression::Rle24,
                3 => Compression::None,
                6 if !is_os2 => Compression::None,
                4 => Compression::Jpeg,
                5 => Compression::Png,
                _ => return Err(CodecError::Unsupported("BMP compression")),
            };
            let per_meter = [field(24)?, field(28)?].map(|n| n as i32 as f32 * METERS_PER_INCH);
            if per_meter.iter().all(|&n| n > 0.0) {
                dpi = Some((per_meter[0], per_meter[1]));
            }
            colors = field(32)? as usize;
            if !is_os2 && matches!(kind, 3 | 6) {
                let count = if kind == 6 || size >= 56 { 4 } else { 3 };
                for (i, mask) in masks.iter_mut().enumerate().take(count) {
                    *mask = long(40 + i * 4).ok_or(SHORT)?;
                }
                if size == 40 {
                    palette_at += count * 4;
                }
            }
        } else {
            return Err(CodecError::Unsupported("BMP header"));
        }
        if masks == [0; 4] {
            masks = match bits {
                16 => [0x7c00, 0x03e0, 0x001f, 0],
                _ => [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0],
            };
        }
        // Files that say 0 mean right after the palette.
        let most = if bits <= 8 { 1 << bits } else { 0 };
        let mut entries = if colors == 0 { most } else { colors.min(most) };
        if pixels_at > palette_at {
            entries = entries.min((pixels_at - palette_at) / entry_size);
        }
        let palette = data
            .get(palette_at..)
            .unwrap_or_default()
            .chunks_exact(entry_size)
            .take(entries)
            .flat_map(|entry| [entry[2], entry[1], entry[0]])
            .collect();
        let pixels_at = if pixels_at == 0 {
            palette_at.saturating_add(entries * entry_size)
        } else {
            pixels_at
        };
        // `MBED` in the color space field of a version 5 header.
        let icc = if size >= 124 && long(56) == Some(0x4d42_4544) {
            let start = at.saturating_add(long(112).unwrap_or(0) as usize);
            let length = long(116).unwrap_or(0) as usize;
            data.get(start..start.saturating_add(length))
                .filter(|icc| !icc.is_empty())
        } else {
            None
        };
        let header = Self {
            width,
            height: height.unsigned_abs(),
            top_down: height < 0,
            bits,
            compression,
            fields: masks.map(Field::new),
            palette,
            pixels: data.get(pixels_at..).unwrap_or_default(),
            dpi,
            icc,
        };
        let depth_fits = match compression {
            Compression::None => matches!(bits, 1 | 2 | 4 | 8 | 16 | 24 | 32 | 64),
            Compression::Rle4 => bits == 4,
            Compression::Rle8 => bits == 8,
            Compression::Rle24 => bits == 24,
            Compression::Huffman => bits == 1,
            Compression::Jpeg | Compression::Png => true,
        };
        if !depth_fits {
            return Err(CodecError::Unsupported("BMP pixel depth"));
        }
        Ok(header)
    }

    fn depth(&self) -> u8 {
        if self.bits == 64 { 16 } else { 8 }
    }

    fn model(&self) -> SampleModel {
        if self.bits <= 8 {
            SampleModel::Indexed {
                palette: Arc::from(self.palette.as_slice()),
            }
        } else {
            SampleModel::Rgb
        }
    }

    fn alpha(&self) -> AlphaMode {
        let has_alpha = self.bits == 64 || (self.bits > 8 && self.fields[3].is_some());
        if has_alpha {
            AlphaMode::Straight
        } else {
            AlphaMode::None
        }
    }

    /// Decodes everything but embedded files.
    fn decode(&self, limit: usize) -> Outcome {
        let mut image = ImageData::new(
            self.width,
            self.height,
            self.depth(),
            self.model(),
            self.alpha(),
            limit,
        )?;
        let mut error = None;
        let stride = packed_stride(self.width, 1, self.bits as u8)?
            .checked_next_multiple_of(4)
            .ok_or(CodecError::LimitExceeded)?;
        let unpacked;
        let (rows, stride) = match self.compression {
            Compression::Rle4 | Compression::Rle8 | Compression::Rle24 => {
                let bytes = image.samples_per_pixel();
                unpacked = self.unpack_runs(bytes, limit, &mut error)?;
                (&unpacked[..], image.stride)
            }
            Compression::Huffman => {
                let stride = packed_stride(self.width, 1, 1)?;
                // White runs are color 0, as in fax machines and TIFF files.
                let params = CcittParams {
                    columns: self.width,
                    rows: self.height,
                    black_is_1: true,
                    ..CcittParams::default()
                };
                let size = checked_size(stride, self.height, limit)?;
                let decoded = crate::decode(self.pixels, &Filter::CcittFax(params), size);
                error = decoded.error;
                unpacked = decoded.data;
                (&unpacked[..], stride)
            }
            _ => (self.pixels, stride),
        };
        let height = self.height as usize;
        if error.is_none() && rows.len() < stride.saturating_mul(height) {
            // The padding of the last row is often missing.
            let used = packed_stride(self.width, 1, self.bits as u8)?;
            if rows.len() < stride.saturating_mul(height - 1).saturating_add(used) {
                error = Some(CodecError::Corrupt("BMP pixels end too soon"));
            }
        }
        for (y, row) in rows.chunks(stride).take(height).enumerate() {
            let y = if self.top_down { y } else { height - 1 - y };
            let start = y * image.stride;
            let out = &mut image.data[start..start + image.stride];
            self.convert(row, out);
        }
        if image.alpha == AlphaMode::Straight && image.bits_per_component == 8 {
            // Some writers leave the alpha channel empty, which would hide the whole image.
            if image
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[3] == 0)
            {
                image
                    .data
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .for_each(|pixel| pixel[3] = 255);
            }
        }
        Ok(DecodedImage { image, error })
    }

    /// Converts one stored row.
    fn convert(&self, row: &[u8], out: &mut [u8]) {
        match self.bits {
            8 => {
                for (to, &from) in out.iter_mut().zip(row) {
                    *to = from;
                }
            }
            1 | 2 | 4 if self.compression == Compression::Rle4 => {
                for (to, &from) in out.iter_mut().zip(row) {
                    *to = from;
                }
            }
            1 | 2 | 4 => {
                for (to, from) in out.iter_mut().zip(samples(row, self.bits)) {
                    *to = from as u8;
                }
            }
            24 => {
                for (to, from) in out
                    .as_chunks_mut::<3>()
                    .0
                    .iter_mut()
                    .zip(row.as_chunks::<3>().0)
                {
                    to.copy_from_slice(&[from[2], from[1], from[0]]);
                }
            }
            64 => {
                // Fixed-point linear light, where 8192 is 1. The order is BGRA.
                for (to, from) in out
                    .as_chunks_mut::<8>()
                    .0
                    .iter_mut()
                    .zip(row.as_chunks::<8>().0)
                {
                    for (i, to) in to.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                        let at = [4, 2, 0, 6][i];
                        let value = i16::from_le_bytes([from[at], from[at + 1]]);
                        let value = f32::from(value) / 8192.0;
                        let sample = if i == 3 {
                            (value * 65_535.0 + 0.5) as u16
                        } else {
                            linear_to_srgb(value)
                        };
                        to.copy_from_slice(&sample.to_be_bytes());
                    }
                }
            }
            bits => {
                let samples = 3 + usize::from(self.fields[3].is_some());
                let bytes = bits as usize / 8;
                for (to, from) in out.chunks_exact_mut(samples).zip(row.chunks_exact(bytes)) {
                    let pixel = from
                        .iter()
                        .rev()
                        .fold(0_u32, |pixel, &byte| pixel << 8 | u32::from(byte));
                    for (to, field) in to.iter_mut().zip(self.fields) {
                        *to = field.map_or(0, |field| field.read(pixel));
                    }
                }
            }
        }
    }

    /// Undoes run-length coding. Pixels that are skipped stay 0.
    ///
    /// The result has `bytes` bytes per pixel and the rows in file order.
    fn unpack_runs(
        &self,
        bytes: usize,
        limit: usize,
        error: &mut Option<CodecError>,
    ) -> Result<Vec<u8>, CodecError> {
        let width = self.width as usize;
        let height = self.height as usize;
        let row_bytes = width.checked_mul(bytes).ok_or(CodecError::LimitExceeded)?;
        let mut out = vec![0; checked_size(row_bytes, self.height, limit)?];
        let (mut x, mut y, mut at) = (0_usize, 0_usize, 0_usize);
        while y < height {
            let Some(&[first, second]) = self.pixels.get(at..at + 2) else {
                *error = Some(CodecError::Corrupt("BMP pixels end too soon"));
                break;
            };
            at += 1;
            let (count, is_run) = match (first, second) {
                (0, 0) => {
                    (x, y) = (0, y + 1);
                    at += 1;
                    continue;
                }
                (0, 1) => break,
                (0, 2) => {
                    let Some(&[right, down]) = self.pixels.get(at + 1..at + 3) else {
                        *error = Some(CodecError::Corrupt("BMP pixels end too soon"));
                        break;
                    };
                    x += usize::from(right);
                    y += usize::from(down);
                    at += 3;
                    continue;
                }
                (0, count) => {
                    at += 1;
                    (usize::from(count), false)
                }
                (count, _) => (usize::from(count), true),
            };
            // `at` is now at the pixel data: one unit for a run, or a list of pixels.
            let stored = if is_run { 1 } else { count };
            let size = match self.compression {
                Compression::Rle4 if is_run => 1,
                Compression::Rle4 => stored.div_ceil(2),
                _ => stored * bytes,
            };
            let source = self.pixels.get(at..).unwrap_or_default();
            for i in 0..count.min(width.saturating_sub(x)) {
                let to = (y * width + x + i) * bytes;
                if self.compression == Compression::Rle4 {
                    let from = if is_run { 0 } else { i / 2 };
                    let pair = source.get(from).copied().unwrap_or(0);
                    out[to] = if i % 2 == 0 { pair >> 4 } else { pair & 15 };
                } else {
                    let from = if is_run { 0 } else { i * bytes };
                    if let Some(pixel) = source.get(from..from + bytes) {
                        out[to..to + bytes].copy_from_slice(pixel);
                    }
                }
            }
            x += count;
            // Lists of pixels are padded to an even size.
            at += if is_run {
                size
            } else {
                size.next_multiple_of(2)
            };
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{decode_image, encode, info};

    /// A file with a 40-byte header. `extra` goes between the header and the pixels.
    fn file(size: (i32, i32), bits: u16, compression: u32, extra: &[u8], pixels: &[u8]) -> Vec<u8> {
        let mut out = b"BM\0\0\0\0\0\0\0\0".to_vec();
        out.extend((54 + extra.len() as u32).to_le_bytes());
        out.extend(40_u32.to_le_bytes());
        out.extend(size.0.to_le_bytes());
        out.extend(size.1.to_le_bytes());
        out.extend(1_u16.to_le_bytes());
        out.extend(bits.to_le_bytes());
        out.extend(compression.to_le_bytes());
        out.extend([0; 4]);
        out.extend(11_811_u32.to_le_bytes());
        out.extend(11_811_u32.to_le_bytes());
        out.extend([0; 8]);
        out.extend(extra);
        out.extend(pixels);
        out
    }

    fn read(file: &[u8]) -> ImageData {
        decode_image(file, &DecodeOptions::default()).unwrap()
    }

    #[test]
    fn rows_are_stored_from_the_bottom() {
        let pixels = [1, 2, 3, 0, 4, 5, 6, 0];
        let image = read(&file((1, 2), 24, 0, &[], &pixels));
        assert_eq!(image.data, [6, 5, 4, 3, 2, 1]);
        assert_eq!(image.dpi.map(|dpi| dpi.0.round()), Some(300.0));
        let image = read(&file((1, -2), 24, 0, &[], &pixels));
        assert_eq!(image.data, [3, 2, 1, 6, 5, 4]);
    }

    #[test]
    fn small_pixels_become_palette_indices() {
        let palette = [3, 2, 1, 0, 6, 5, 4, 0];
        let image = read(&file((3, 1), 1, 0, &palette, &[0b1010_0000, 0, 0, 0]));
        assert_eq!(image.data, [1, 0, 1]);
        let palette = Arc::from(&[1, 2, 3, 4, 5, 6][..]);
        assert_eq!(image.model, SampleModel::Indexed { palette });
    }

    #[test]
    fn bit_fields_are_scaled() {
        let masks: Vec<u8> = [0xf800_u32, 0x07e0, 0x001f]
            .iter()
            .flat_map(|mask| mask.to_le_bytes())
            .collect();
        let image = read(&file((2, 1), 16, 3, &masks, &[0x1f, 0xf8, 0xe0, 0x07]));
        assert_eq!(image.data, [255, 0, 255, 0, 255, 0]);
    }

    #[test]
    fn runs_are_expanded() {
        let palette = [0; 1024];
        // Three 7s, end of line, a list of three, a jump, one 9, end.
        let data = [3, 7, 0, 0, 0, 3, 1, 2, 3, 0, 0, 0, 0, 2, 1, 0, 1, 9, 0, 1];
        let image = read(&file((4, 3), 8, 1, &palette, &data));
        assert_eq!(image.data, [0, 9, 0, 0, 1, 2, 3, 0, 7, 7, 7, 0]);

        let palette = [0; 64];
        let data = [3, 0x12, 0, 3, 0x34, 0x50, 0, 1];
        let image = read(&file((6, 1), 4, 2, &palette, &data));
        assert_eq!(image.data, [1, 2, 1, 3, 4, 5]);
    }

    #[test]
    fn arrays_hold_several_bitmaps() {
        let inner = file((1, 1), 24, 0, &[], &[1, 2, 3, 0]);
        let mut data = Vec::new();
        for i in 0..2_u32 {
            let start = data.len() as u32;
            let next = if i == 0 {
                start + 14 + inner.len() as u32
            } else {
                0
            };
            data.extend(b"BA\0\0\0\0");
            data.extend(next.to_le_bytes());
            data.extend([0; 4]);
            let mut inner = inner.clone();
            inner[10..14].copy_from_slice(&(start + 14 + 54).to_le_bytes());
            data.extend(inner);
        }
        assert_eq!(info(&data).unwrap().frames, 2);
        let options = DecodeOptions {
            frame: 1,
            ..DecodeOptions::default()
        };
        assert_eq!(decode_image(&data, &options).unwrap().data, [3, 2, 1]);
    }

    #[test]
    fn an_embedded_png_is_decoded() {
        let mut inner = ImageData::new(1, 1, 8, SampleModel::Gray, AlphaMode::None, 100).unwrap();
        inner.data[0] = 77;
        let png = encode::png(&inner).unwrap();
        assert_eq!(read(&file((1, 1), 0, 5, &[], &png)).data, [77]);
    }

    #[test]
    fn damaged_files_do_not_panic() {
        let good = file((4, 3), 8, 1, &[0; 1024], &[3, 7, 0, 0, 0, 2, 9]);
        let decoded = decode(&good, &DecodeOptions::default()).unwrap();
        assert!(decoded.error.is_some());
        for at in (0..54).chain(1078..good.len()) {
            for value in [0, 1, 0x7f, 0x80, 0xff] {
                let mut bad = good.clone();
                bad[at] = value;
                let options = DecodeOptions {
                    limit: 1 << 16,
                    ..DecodeOptions::default()
                };
                let _ = decode(&bad, &options);
                let _ = decode(&bad[..at], &options);
            }
        }
    }
}
