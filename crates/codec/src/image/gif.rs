//! GIF decoder.
//!
//! A frame that covers the whole screen without transparency comes out as palette indices.
//! Any other frame depends on what was shown before, so it is composed as RGBA.

use std::sync::Arc;

use super::bytes::Endian;
use super::{
    AlphaMode, DecodeOptions, DecodedImage, ImageData, ImageFormat, ImageInfo, Outcome,
    SampleModel, checked_size,
};
use crate::CodecError;

/// Colors for files without any color table.
const BLACK_AND_WHITE: &[u8] = &[0, 0, 0, 255, 255, 255];

const DAMAGED: CodecError = CodecError::Corrupt("GIF data ends too soon");

/// What happens to a frame before the next one is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Disposal {
    Keep,
    Clear,
    Restore,
}

/// A frame that was found but not decompressed yet.
#[derive(Debug, Clone)]
struct Frame<'a> {
    left: usize,
    top: usize,
    width: usize,
    height: usize,
    interlaced: bool,
    palette: &'a [u8],
    transparent: Option<u8>,
    disposal: Disposal,
    /// Starts with the minimum code size, followed by data blocks.
    data: &'a [u8],
}

struct File<'a> {
    width: usize,
    height: usize,
    frames: Vec<Frame<'a>>,
}

impl File<'_> {
    /// Whether nothing under this frame can be seen.
    fn is_opaque(&self, frame: &Frame<'_>) -> bool {
        frame.transparent.is_none()
            && (frame.left, frame.top) == (0, 0)
            && frame.width >= self.width
            && frame.height >= self.height
    }
}

pub(super) fn info(data: &[u8]) -> Result<ImageInfo, CodecError> {
    let file = parse(data)?;
    let first = file.frames.first().ok_or(DAMAGED)?;
    Ok(ImageInfo {
        format: ImageFormat::Gif,
        width: side(file.width)?,
        height: side(file.height)?,
        frames: file.frames.len(),
        bits_per_component: 8,
        model: if file.is_opaque(first) {
            SampleModel::Indexed {
                palette: Arc::from(first.palette),
            }
        } else {
            SampleModel::Rgb
        },
        dpi: None,
    })
}

pub(super) fn decode(data: &[u8], options: &DecodeOptions) -> Outcome {
    let file = parse(data)?;
    let frames = file
        .frames
        .get(..=options.frame)
        .ok_or(CodecError::Corrupt("no such frame"))?;
    let mut error = None;
    if let Some(last) = frames.last().filter(|frame| file.is_opaque(frame)) {
        let mut image = ImageData::new(
            side(file.width)?,
            side(file.height)?,
            8,
            SampleModel::Indexed {
                palette: Arc::from(last.palette),
            },
            AlphaMode::None,
            options.limit,
        )?;
        let pixels = decompress(last, options.limit, &mut error)?;
        for (row, line) in pixels.chunks(last.width).enumerate() {
            if let Some(out) = row_of(&mut image, last.row(row)) {
                let count = line.len().min(out.len());
                out[..count].copy_from_slice(&line[..count]);
            }
        }
        return Ok(DecodedImage { image, error });
    }

    let mut image = ImageData::new(
        side(file.width)?,
        side(file.height)?,
        8,
        SampleModel::Rgb,
        AlphaMode::Straight,
        options.limit,
    )?;
    for (i, frame) in frames.iter().enumerate() {
        let is_last = i + 1 == frames.len();
        let before = (frame.disposal == Disposal::Restore && !is_last).then(|| image.data.clone());
        let pixels = decompress(frame, options.limit, &mut error)?;
        for (row, line) in pixels.chunks(frame.width).enumerate() {
            let Some(out) = row_of(&mut image, frame.top + frame.row(row)) else {
                continue;
            };
            for (pixel, &index) in out
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .skip(frame.left)
                .zip(line)
            {
                if Some(index) == frame.transparent {
                    continue;
                }
                let at = usize::from(index) * 3;
                let color = frame.palette.get(at..at + 3).unwrap_or(&[0; 3]);
                pixel[..3].copy_from_slice(color);
                pixel[3] = 255;
            }
        }
        if is_last {
            break;
        }
        if let Some(before) = before {
            image.data = before;
        } else if frame.disposal == Disposal::Clear {
            for y in frame.top..(frame.top + frame.height).min(file.height) {
                if let Some(out) = row_of(&mut image, y) {
                    out.as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .skip(frame.left)
                        .take(frame.width)
                        .for_each(|pixel| pixel.fill(0));
                }
            }
        }
    }
    Ok(DecodedImage { image, error })
}

fn side(side: usize) -> Result<u32, CodecError> {
    u32::try_from(side).map_err(|_| CodecError::LimitExceeded)
}

fn row_of(image: &mut ImageData, y: usize) -> Option<&mut [u8]> {
    image.data.chunks_exact_mut(image.stride).nth(y)
}

impl Frame<'_> {
    /// The row that is stored as number `index`.
    fn row(&self, index: usize) -> usize {
        if !self.interlaced {
            return index;
        }
        // Four passes: every 8th row, those in between, and so on.
        let mut index = index;
        for (start, step) in [(0, 8), (4, 8), (2, 4), (1, 2)] {
            let rows = self.height.saturating_sub(start).div_ceil(step);
            if index < rows {
                return start + index * step;
            }
            index -= rows;
        }
        // Only reached for rows past the end.
        self.height
    }
}

/// Finds all frames. A file that is cut short gives the frames that have started.
fn parse(data: &[u8]) -> Result<File<'_>, CodecError> {
    let number = |at: usize| Endian::Little.u16(data, at).map(usize::from);
    let (Some(mut width), Some(mut height), Some(&flags)) = (number(6), number(8), data.get(10))
    else {
        return Err(DAMAGED);
    };
    let mut at = 13;
    let mut global = None;
    if flags & 0x80 != 0 {
        let size = 3 * (2 << (flags & 7));
        global = data.get(at..at + size);
        at += size;
    }
    let mut frames = Vec::new();
    let mut transparent = None;
    let mut disposal = Disposal::Keep;
    while let Some(&kind) = data.get(at) {
        at += 1;
        match kind {
            0x21 => {
                if data.get(at) == Some(&0xf9)
                    && let Some(&[flags, _, _, index]) = data.get(at + 2..at + 6)
                {
                    transparent = (flags & 1 != 0).then_some(index);
                    disposal = match flags >> 2 & 7 {
                        2 => Disposal::Clear,
                        3 => Disposal::Restore,
                        _ => Disposal::Keep,
                    };
                }
                at = skip_blocks(data, at + 1);
            }
            0x2c => {
                let (Some(left), Some(top), Some(w), Some(h), Some(&flags)) = (
                    number(at),
                    number(at + 2),
                    number(at + 4),
                    number(at + 6),
                    data.get(at + 8),
                ) else {
                    break;
                };
                at += 9;
                let mut palette = global.unwrap_or(BLACK_AND_WHITE);
                if flags & 0x80 != 0 {
                    let size = 3 * (2 << (flags & 7));
                    palette = data.get(at..at + size).unwrap_or(palette);
                    at += size;
                }
                let Some(body) = data.get(at..) else { break };
                if w > 0 && h > 0 {
                    frames.push(Frame {
                        left,
                        top,
                        width: w,
                        height: h,
                        interlaced: flags & 0x40 != 0,
                        palette,
                        transparent: transparent.take(),
                        disposal: std::mem::replace(&mut disposal, Disposal::Keep),
                        data: body,
                    });
                }
                at = skip_blocks(data, at + 1);
            }
            // Zeros between blocks are harmless.
            0 => {}
            _ => break,
        }
    }
    let first = frames.first().ok_or(DAMAGED)?;
    if width == 0 || height == 0 {
        width = first.left + first.width;
        height = first.top + first.height;
    }
    Ok(File {
        width,
        height,
        frames,
    })
}

/// The position after a chain of data blocks.
fn skip_blocks(data: &[u8], mut at: usize) -> usize {
    while let Some(&size) = data.get(at) {
        at += 1 + usize::from(size);
        if size == 0 {
            break;
        }
    }
    at
}

/// Undoes the LZW compression of a frame. Returns fewer pixels if the data is damaged.
fn decompress(
    frame: &Frame<'_>,
    limit: usize,
    error: &mut Option<CodecError>,
) -> Result<Vec<u8>, CodecError> {
    let size = checked_size(frame.width, side(frame.height)?, limit)?;
    let Some((&code_size, mut blocks)) = frame.data.split_first() else {
        *error = Some(DAMAGED);
        return Ok(Vec::new());
    };
    if !(1..=8).contains(&code_size) {
        *error = Some(CodecError::Corrupt("GIF code size"));
        return Ok(Vec::new());
    }
    let mut packed = Vec::new();
    while let Some((&count, rest)) = blocks.split_first() {
        if count == 0 {
            break;
        }
        let (block, rest) = rest.split_at(rest.len().min(usize::from(count)));
        packed.extend_from_slice(block);
        blocks = rest;
    }
    let mut pixels = Vec::new();
    lzw(&packed, u32::from(code_size), size, &mut pixels);
    if pixels.len() < size {
        *error = Some(DAMAGED);
    }
    Ok(pixels)
}

/// Decodes up to `size` bytes of GIF LZW data, whose codes start at the low end of each byte.
pub(super) fn lzw(packed: &[u8], code_size: u32, size: usize, out: &mut Vec<u8>) {
    const TABLE: usize = 4096;
    let clear = 1_usize << code_size;
    let end = clear + 1;
    // Each entry repeats part of the output: where it starts and how long it is.
    let mut entries = [(0_usize, 0_usize); TABLE];
    let mut next = end + 1;
    let mut width = code_size + 1;
    // Start and length of the string before this one.
    let mut previous: Option<(usize, usize)> = None;
    let (mut buffer, mut available) = (0_u32, 0);
    let mut input = packed.iter();
    while out.len() < size {
        while available < width {
            let Some(&byte) = input.next() else { return };
            buffer |= u32::from(byte) << available;
            available += 8;
        }
        let code = (buffer & ((1 << width) - 1)) as usize;
        buffer >>= width;
        available -= width;
        if code == clear {
            next = end + 1;
            width = code_size + 1;
            previous = None;
            continue;
        }
        if code == end {
            return;
        }
        let start = out.len();
        // The new entry is the previous string and the byte after it, which is written now.
        if let (Some((from, length)), true) = (previous, next < TABLE) {
            entries[next] = (from, length + 1);
            next += 1;
        }
        let length = if code < clear {
            out.push(code as u8);
            1
        } else if code < next {
            let (from, length) = entries[code];
            for i in from..from + length {
                // The last byte of a new entry may be the first one written here.
                let Some(&byte) = out.get(i) else { return };
                out.push(byte);
            }
            length
        } else {
            return;
        };
        previous = Some((start, length));
        if next == 1 << width && width < 12 {
            width += 1;
        }
    }
    out.truncate(size);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{decode_image, info};

    /// Packs codes of `width` bits that never grow, with a clear code first.
    fn pack(codes: &[u16], width: u32) -> Vec<u8> {
        let (mut out, mut buffer, mut used) = (Vec::new(), 0_u32, 0);
        for &code in codes {
            buffer |= u32::from(code) << used;
            used += width;
            while used >= 8 {
                out.push(buffer as u8);
                buffer >>= 8;
                used -= 8;
            }
        }
        if used > 0 {
            out.push(buffer as u8);
        }
        out
    }

    /// A 2 x 2 screen with four colors.
    fn header() -> Vec<u8> {
        let mut file = b"GIF89a\x02\0\x02\0\x81\0\0".to_vec();
        file.extend([0, 0, 0, 10, 10, 10, 20, 20, 20, 30, 30, 30]);
        file
    }

    fn frame(file: &mut Vec<u8>, place: [u8; 4], control: Option<(u8, u8)>, pixels: &[u16]) {
        if let Some((flags, transparent)) = control {
            file.extend([0x21, 0xf9, 4, flags, 0, 0, transparent, 0]);
        }
        file.push(0x2c);
        for side in place {
            file.extend([side, 0]);
        }
        file.push(0);
        // Clearing after every second pixel keeps the codes at three bits.
        let mut codes = Vec::new();
        for pair in pixels.chunks(2) {
            codes.push(4);
            codes.extend(pair);
        }
        codes.push(5);
        let data = pack(&codes, 3);
        file.extend([2, data.len() as u8]);
        file.extend(data);
        file.push(0);
    }

    #[test]
    fn a_plain_frame_keeps_its_palette() {
        let mut file = header();
        frame(&mut file, [0, 0, 2, 2], None, &[0, 1, 2, 3]);
        file.push(0x3b);
        let image = decode_image(&file, &DecodeOptions::default()).unwrap();
        assert_eq!(image.data, [0, 1, 2, 3]);
        assert_eq!(info(&file).unwrap().model, image.model);
    }

    #[test]
    fn frames_are_drawn_over_each_other() {
        let mut file = header();
        frame(&mut file, [0, 0, 2, 2], None, &[1, 1, 1, 1]);
        // Transparent on the left; clears itself afterwards.
        frame(&mut file, [0, 0, 2, 1], Some((0b1001, 0)), &[0, 2]);
        frame(&mut file, [1, 1, 1, 1], None, &[3]);
        assert_eq!(info(&file).unwrap().frames, 3);
        let get = |frame| {
            let options = DecodeOptions {
                frame,
                ..DecodeOptions::default()
            };
            decode(&file, &options).map(|decoded| {
                let (pixels, _) = decoded.image.data.as_chunks::<4>();
                pixels
                    .iter()
                    .map(|pixel| (pixel[0], pixel[3]))
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            get(1).unwrap(),
            [(10, 255), (20, 255), (10, 255), (10, 255)]
        );
        assert_eq!(get(2).unwrap(), [(0, 0), (0, 0), (10, 255), (30, 255)]);
        assert!(get(3).is_err());
    }

    #[test]
    fn interlaced_rows_go_to_their_places() {
        let frame = Frame {
            left: 0,
            top: 0,
            width: 1,
            height: 10,
            interlaced: true,
            palette: &[],
            transparent: None,
            disposal: Disposal::Keep,
            data: &[],
        };
        let rows: Vec<usize> = (0..10).map(|i| frame.row(i)).collect();
        assert_eq!(rows, [0, 8, 4, 2, 6, 1, 3, 5, 7, 9]);
    }

    #[test]
    fn repeated_strings_are_expanded() {
        // 1, then the entry being defined (6 = "11"), then 7 = "111".
        let mut out = Vec::new();
        lzw(&pack(&[4, 1, 6, 7], 3), 2, 6, &mut out);
        assert_eq!(out, [1; 6]);
    }

    #[test]
    fn damaged_files_do_not_panic() {
        let mut file = header();
        frame(&mut file, [0, 0, 2, 2], None, &[0, 1, 2, 3]);
        for end in 0..file.len() {
            let _ = decode(&file[..end], &DecodeOptions::default());
        }
        let mut huge = file.clone();
        huge[6..10].fill(0xff);
        assert_eq!(
            decode(&huge, &DecodeOptions::default()).err(),
            Some(CodecError::LimitExceeded)
        );
    }
}
